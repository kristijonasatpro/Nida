//! Mixer - Top-level compositor that owns channels, crossfader, master effects, and modulation

mod main_transition;
mod program;
mod render;
mod transition;

#[cfg(test)]
mod blank_tests;
#[cfg(test)]
mod kept_tests;
#[cfg(test)]
mod main_pass_tests;
#[cfg(test)]
mod main_through_tests;
#[cfg(test)]
mod still_tests;

pub use program::{
    MainFade, MainProgram, MainSnapshot, MainSource, MainTransition, MixMode, DEFAULT_FADE_SECS,
};

pub use transition::{
    AutoCrossfade, BeatSyncCrossfade, CrossfadeEasing, SequencerState, StepKind, TransitionEffect,
    TransitionSequence, TransitionStep,
};

use crate::channel::Channel;
use crate::deck::Effect;
use crate::macros::MacroBank;
use crate::modulation::ModulationEngine;
use crate::renderer::lut::{LoadedLut, LutPipeline};
pub use crate::renderer::tonemap::TonemapMode;
use crate::renderer::{BlitPipeline, CompositeBlitPipeline, GpuContext, TonemapPipeline};
use anyhow::Result;

/// Where an effect lives, resolved from its globally-unique UUID.
///
/// The indices are transient — valid only until the owning chain is mutated.
/// Resolve immediately before use; never store or hand one to a client. See
/// [`/spec/api-addressing.md`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectLocation {
    Deck {
        channel_idx: usize,
        deck_idx: usize,
        effect_idx: usize,
    },
    Channel {
        channel_idx: usize,
        effect_idx: usize,
    },
    Master {
        effect_idx: usize,
    },
}

impl EffectLocation {
    /// Index of the effect within its own chain.
    pub fn effect_idx(&self) -> usize {
        match *self {
            EffectLocation::Deck { effect_idx, .. }
            | EffectLocation::Channel { effect_idx, .. }
            | EffectLocation::Master { effect_idx } => effect_idx,
        }
    }
}

/// Per-frame GPU timing allocation context.
/// Hands out (`begin_query`, `end_query`) index pairs from a shared `QuerySet`.
pub struct GpuTimingFrame {
    /// Maximum number of queries in the set (must be even: pairs of begin/end)
    max_queries: u32,
    /// Next available query index
    next_index: u32,
    /// Records which (`ch_idx`, `deck_idx`) owns which query pair
    pub allocations: Vec<(usize, usize, u32, u32)>,
}

impl GpuTimingFrame {
    pub fn new(max_queries: u32) -> Self {
        Self {
            max_queries,
            next_index: 0,
            allocations: Vec::new(),
        }
    }

    /// Allocate a (begin, end) query index pair for a deck.
    /// Returns None if capacity exhausted.
    pub fn allocate(&mut self, ch_idx: usize, deck_idx: usize) -> Option<(u32, u32)> {
        if self.next_index + 2 > self.max_queries {
            return None;
        }
        let begin = self.next_index;
        let end = self.next_index + 1;
        self.next_index += 2;
        self.allocations.push((ch_idx, deck_idx, begin, end));
        Some((begin, end))
    }

    /// The pair handed out last is given back: its deck drew nothing, so
    /// neither time stamp was written. Left handed out, the pair would be
    /// read back holding whatever an earlier frame wrote there — another
    /// draw's time, taken for this deck's.
    pub fn release_last(&mut self) {
        if self.allocations.pop().is_some() {
            self.next_index -= 2;
        }
    }

    /// Number of queries actually written this frame.
    pub fn query_count(&self) -> u32 {
        self.next_index
    }
}

/// Everything sampled from outside the mixer that a single frame's rendering
/// depends on.
///
/// Grouped rather than passed positionally because the set grows as the engine
/// gains clocks: the transport joins it without touching every call site.
/// See /spec/timebase.md.
#[derive(Clone, Copy)]
pub struct FrameInputs<'a> {
    /// Primary audio source, used for beat-synced crossfades and sequences.
    pub audio_data: &'a crate::audio::AudioData,
    /// Per-source audio analysis for the modulation engine.
    pub audio_values: &'a crate::modulation::AudioValues,
    /// Scalar analyzer outputs collected from every deck.
    pub analyzer_values: &'a crate::modulation::AnalyzerValues,
    /// Monotonic beat position from the resolved clock, or `None` when no
    /// clock source is active, which freezes beat-locked modulators.
    pub beat_time: Option<f64>,
    /// Show position from the transport, or `None` until it has run, which
    /// freezes transport-locked modulators.
    pub transport: Option<crate::timebase::TransportSample>,
    /// Seconds on the free-running clock, which is what `TIME` reaches every
    /// shader as. `None` reads the mixer's own wall clock, which is what a live
    /// show wants.
    ///
    /// A caller supplies it when frames are not paced by the wall: a test
    /// measuring how a picture changes between frames would otherwise be
    /// measuring how fast the machine renders, and rendering a show to disk
    /// faster (or slower) than real time needs the same handle.
    pub free_run_time: Option<f32>,
}

/// Mixer - Top-level compositor
/// How a frame will be shown, for what moves by whole frames.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameTiming {
    /// When the screen's refresh that called for this frame came, when a
    /// refresh starts frames: moved on by that, not by when the frame
    /// happened to start.
    pub refresh_at: Option<std::time::Instant>,
    /// A screen's refresh starts each frame, so each is shown once in turn:
    /// moved on a frame per frame (see `VardaApp::frames_follow_a_screen`).
    pub held: bool,
}

/// How often a channel shown only as a tile in the control window is drawn:
/// plenty for a thumbnail — a clock turns over once a second — at a sixth of
/// the cost of every frame at 60.
pub const TILE_FPS: u32 = 10;

/// Every how many frames a tile is drawn at `target_fps` (see [`TILE_FPS`]):
/// rounded, so a 30 fps show draws tiles every third frame, not — 30 / 20
/// rounding down to 1 — every frame.
pub fn tile_every(target_fps: u32) -> u32 {
    let fps = if target_fps == 0 { 60 } else { target_fps };
    ((fps + TILE_FPS / 2) / TILE_FPS).max(1)
}

/// How long an off-air channel's tile is left undrawn once its draw has
/// made frames start late, in seconds: the shortest, and the longest (see
/// `Mixer::frame_started_late`). Doubled each time its draw does so again,
/// halved each time it does not.
pub const TILE_REST_SECS: (u32, u32) = (1, 8);

/// How a channel was drawn in the last frame, and for what — for the
/// operator who asks what the GPU's time goes on (KJ's show of 1 Dec 2026:
/// 33 inputs drawn of 59, three of them shown nowhere he could see).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Drawn {
    /// Every frame: it is on air.
    OnAir,
    /// Every frame: the app asked for it (cued in the control window, on a
    /// bus, shown by an output — see `VardaApp::watched_reasons`).
    Watched,
    /// Every frame: it reads its own picture of the frame before.
    Loop,
    /// Every frame: the channel at this index, itself drawn every frame,
    /// shows it.
    ShownIn(usize),
    /// A few times a second, kept ready: it is staged on a bus's Preview
    /// and seen nowhere else (see `Mixer::kept_ready`).
    Ready,
    /// A few times a second, for its tile in the control window (or for
    /// one that shows it).
    Tile,
    /// Its tile is left undrawn for now: its draw made frames start late.
    Resting,
    /// Not at all: off air, and nothing shows it.
    #[default]
    No,
}

/// An off-air channel's tile whose draw made a frame start late.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TileRest {
    /// The frame its tile is left undrawn till.
    until: u32,
    /// How many frames it was last left for — none yet: its draw was
    /// followed by a late frame once, which may have been chance.
    frames: u32,
}

impl TileRest {
    /// Whether the tile is left undrawn on `frame` (frames count round:
    /// "till" is ahead by less than half the count).
    fn resting(self, frame: u32) -> bool {
        let ahead = self.until.wrapping_sub(frame);
        self.frames > 0 && ahead > 0 && ahead < u32::MAX / 2
    }

    /// Whether the tile has been left undrawn and is being tried again: its
    /// rest is over, and what its next draws do to the frames after them
    /// says whether it is given another.
    fn tried_again(self, frame: u32) -> bool {
        self.frames > 0 && !self.resting(frame)
    }
}

/// What becomes of a tile's rest (see `Mixer::frame_started_late`) once the
/// frame after its draw has started — late, or not: `rest` as it was
/// (`None`: nothing held against it), `frame` the frame now, at
/// `target_fps`. `None`: nothing is held against it any more.
///
/// A first late frame after its draw is noted and no more — a show has a
/// late frame now and then, and whichever tile was drawn before it is not
/// to blame; a second leaves the tile for [`TILE_REST_SECS`]' shortest,
/// each one after that for twice as long, up to the longest. A draw that is
/// followed by a frame on time halves the rest it was last given; down to
/// the shortest, it is forgotten.
fn tile_rest_after(
    rest: Option<TileRest>,
    started_late: bool,
    frame: u32,
    target_fps: u32,
) -> Option<TileRest> {
    let fps = if target_fps == 0 { 60 } else { target_fps };
    let (shortest, longest) = (fps * TILE_REST_SECS.0, fps * TILE_REST_SECS.1);
    match (rest, started_late) {
        (None, false) => None,
        // Noted: nothing left yet.
        (None, true) => Some(TileRest {
            until: frame,
            frames: 0,
        }),
        (Some(rest), true) => {
            let frames = (rest.frames * 2).clamp(shortest, longest);
            Some(TileRest {
                until: frame.wrapping_add(frames),
                frames,
            })
        }
        (Some(rest), false) if rest.frames <= shortest => None,
        (Some(rest), false) => Some(TileRest {
            until: frame,
            frames: rest.frames / 2,
        }),
    }
}

/// Whether a new mixer draws a slow deck less often when frames run late
/// (see `Mixer::slow_layers_less_often`). A show does. A test build does
/// not: a test draws its frames back to back with no frame's time to keep,
/// and how long they take there says how busy the machine is with the
/// other tests, not what the show costs — a deck's first draw taking
/// 10 ms on a loaded machine left it undrawn the next frame, and a test
/// reading its picture failed. A test of the rule turns it on.
const fn slow_layers_less_often_by_default() -> bool {
    !cfg!(any(test, feature = "test-fixtures"))
}

// The flags are unrelated render switches (visible parts, tiles, tap
// state…), not one state enum.
#[allow(clippy::struct_excessive_bools)]
pub struct Mixer {
    /// Channels (default 2: A and B)
    channels: Vec<Channel>,

    /// Monotonic counter for generating unique channel names (never decremented)
    next_channel_index: usize,

    /// Crossfader position (0.0 = Ch 0, 1.0 = Ch 1)
    crossfader: f32,

    /// How the master is made: layered channels, or Main with overlays.
    mix_mode: MixMode,

    /// What is on Main, used in [`MixMode::Program`].
    main: MainProgram,

    /// Active auto-crossfade (if any)
    auto_crossfade: Option<AutoCrossfade>,

    /// Pending beat-synced crossfade (if any)
    beat_sync_crossfade: Option<BeatSyncCrossfade>,

    /// Global modulation engine
    modulation: ModulationEngine,

    /// User-defined macro controls (one control → many parameter targets).
    macros: MacroBank,

    /// Arrangement mode data, when this scene has one. Held beside the
    /// modulation graph it references so a snapshot captures both together.
    /// See /spec/arrangement.md.
    arrangement: Option<crate::arrangement::ArrangementConfig>,

    /// True while the arrangement is driving every deck it owns to zero with
    /// the transport running. Read once per frame by the app, which raises a
    /// dismissible notification. See /spec/transport.md § Black-output detection.
    arrangement_blacked_out: bool,

    /// Start time for TIME-based modulation
    start_time: std::time::Instant,

    /// Resolves every timebase once per frame for the modulation engine.
    /// See /spec/timebase.md.
    timebases: crate::timebase::TimebaseResolver,

    /// Last render time for dt calculation
    last_render_time: std::time::Instant,

    /// Composite output texture (all channels mixed, pre-master effects)
    composite_texture: wgpu::Texture,
    composite_view: wgpu::TextureView,

    /// A 1x1 cleared texture, sampled when a feed resolves to nothing.
    ///
    /// A production bus can legitimately be black — nothing taken yet, or a
    /// route the load refused to trust. Returning "no view" for that would make
    /// the destination skip its blit and keep showing the *previous* frame,
    /// which is the one thing a black bus must not do. One pixel is enough: it
    /// is sampled across the whole target.
    black_view: wgpu::TextureView,
    /// Whether `black_view` has been cleared: nothing else writes it, so once
    /// is enough (see `clear_black_source`).
    black_cleared: std::sync::atomic::AtomicBool,

    /// Ping-pong texture for master effect chain
    effect_ping_texture: wgpu::Texture,
    effect_ping_view: wgpu::TextureView,

    /// Holds the master program *before* tonemap and LUT, kept only while some
    /// deck taps it. Every deck renders before the master composite, so a
    /// single buffer already gives uniform N-1 semantics with no copy.
    /// See spec/program-tap.md.
    master_tap: Option<(wgpu::Texture, wgpu::TextureView)>,

    /// The buses' pictures of the frame before, for the decks that tap a
    /// bus, by bus UUID: the view and its size in pixels. A bus is the
    /// app's, put together after the mixer's frame, so its picture is
    /// handed in each frame before [`Self::prepare_taps`]
    /// ([`Self::set_bus_taps`]) — none for a bus not tapped till now, or
    /// gone.
    bus_taps: std::collections::HashMap<String, (wgpu::TextureView, (u32, u32))>,
    /// Every bus, (UUID, name): what a bus tap is named after.
    bus_labels: Vec<(String, String)>,
    /// An input some layer shows at another size than it is keeps a copy
    /// of its picture as code values, which that layer filters (see
    /// `Channel::coded_view`), as `NIDA_TAPS_CODED` said when the mixer was
    /// made (see [`taps_filtered_as_coded_of`]); else such a layer filters
    /// the picture as light, as before.
    taps_filtered_as_coded: bool,
    /// What makes those copies; built the first time one is made.
    pub(super) coded_copy: Option<BlitPipeline>,

    /// Master effect chain (applied to final composite)
    master_effects: Vec<Effect>,

    /// Frame counter
    frame_count: u32,

    /// Smoothed GPU load ratio (EMA): `actual_frame_time` / `cpu_render_time`.
    /// When > 1.0, GPU execution takes longer than CPU encoding — shaders are
    /// GPU-bound and `render_cost_us` underestimates true cost by this factor.
    gpu_load_ratio: f32,

    /// Smoothed GPU utilization % (0–100): sum of per-deck GPU render costs
    /// divided by frame budget. Uses GPU timestamp data when available,
    /// falls back to CPU-measured render cost × `gpu_load_ratio`.
    gpu_utilization: f32,

    /// Shader-based composite pipeline for blending channels (all blend modes via uniform)
    composite_pipeline: CompositeBlitPipeline,

    /// Simple blit pipeline for first-channel copy
    blit_pipeline: BlitPipeline,
    /// Blend-unit pipelines for Add and Screen channels (see
    /// [`crate::renderer::blit::ADD_BLENDING`]).
    add_pipeline: BlitPipeline,
    screen_pipeline: BlitPipeline,
    /// The new picture added over the old in Main's dissolve, colour and
    /// coverage weighted alike (see [`crate::renderer::blit::SUM_BLENDING`]).
    sum_pipeline: BlitPipeline,

    /// Tonemap pipeline (bypass or a curve) applied after master effects
    tonemap_pipeline: TonemapPipeline,

    /// Current tonemap mode
    tonemap_mode: TonemapMode,

    /// LUT pipeline for applying 3D LUTs after tonemapping
    lut_pipeline: LutPipeline,

    /// Currently loaded LUT (applied after tonemap, before output)
    active_lut: Option<LoadedLut>,

    /// Active transition effect (replaces opacity-based crossfade when set)
    active_transition: Option<TransitionEffect>,
    /// Main's transitions other than a fade: their shaders, pipelines and
    /// textures (see `main_transition`).
    main_transitions: main_transition::MainTransitions,

    /// Transition sequences (channel-to-channel automation). Multiple named sequences supported.
    transition_sequences: Vec<TransitionSequence>,

    /// Cached sub-mix textures for multi-channel surface assignments.
    /// Key: sorted channel indices, Value: (texture, view).
    sub_mix_cache: std::collections::HashMap<Vec<usize>, (wgpu::Texture, wgpu::TextureView)>,
    /// Cached tonemapped copies of individual channel composites.
    /// Used when surfaces source from Channel(idx) — the raw channel composite
    /// can't be tonemapped in-place since it feeds into the mixer composite.
    tonemapped_channel_cache: std::collections::HashMap<usize, (wgpu::Texture, wgpu::TextureView)>,

    /// Decks shown on their own outside Main — alone on a bus, or being
    /// edited — by UUID, set by the app each frame. They render even when a
    /// deck covering their channel hides them there.
    pub decks_shown_alone: Vec<String>,
    /// How this frame will be shown, for what moves by whole frames (a
    /// playlist's transition). Set each frame before [`Mixer::render`].
    pub frame_timing: FrameTiming,
    /// The control window shows every channel's picture as a tile: a channel
    /// off air and not otherwise needed is drawn a few times a second for it
    /// (see [`TILE_FPS`]) instead of not at all, which froze its tile until
    /// it was selected. Set by the app.
    pub tile_previews: bool,
    /// The channels whose tiles are seen this frame (set by the app): an
    /// off-air channel is drawn for its tile only while it is seen — with
    /// fifty inputs, most off air and many scrolled away, the rest cost
    /// nothing.
    pub tile_channels: Vec<usize>,
    /// The channels staged on a bus's Preview and asked for by nothing else
    /// (set by the app each frame — in Program mode only: in the layered
    /// mixer an input at no weight can still show through the one over
    /// it; they are among `render`'s watched channels too): drawn as a tile is — a few times a second, on their
    /// turn, giving way when their draws make frames late — whether a tile
    /// of theirs is seen or not, and in a Nida with no control window too.
    ///
    /// They were drawn every frame, "so a live camera there is already
    /// running when it is cut" — but a camera runs whether its input is
    /// drawn or not, and an input cut to Program is drawn in that very
    /// frame, as any input taken to air is. What every frame bought was
    /// nothing anyone saw: a bus's Preview is shown nowhere but as the
    /// input's own tile. And it cost the input's whole draw: two generator
    /// layers at 2160 lines, 60 a second, left on a Preview took 46 points
    /// of a Mac mini's GPU — 51 on Program (9 Dec 2026). Drawn a few times
    /// a second it stays made — its pipelines, its textures — and its
    /// picture is never more than a tile's while old when it is cut.
    pub kept_ready: Vec<usize>,
    /// The frame each channel was last drawn on, by UUID: one a seen tile
    /// shows is drawn with it only if it has not been for a tile's while.
    drawn_on: std::collections::HashMap<String, u32>,
    /// Whether this frame started more than half a frame late — as the late
    /// frames shown are counted — set by the app before each
    /// [`Mixer::render`], which takes it; `None` where its start tells
    /// nothing (after a pause; a show with no rate; a test that tells
    /// nothing): the tiles it would speak of are then left as they are. A
    /// channel drawn for its tile is drawn whole, at the
    /// show's size, on one frame in six: one heavy to draw costs all of
    /// that in the one frame, and the next waits for the GPU to be done
    /// with it — ten frames a second started late for a thumbnail (a show
    /// Mac, 30 Nov: 24 generators off air beside an empty Main read 50 late
    /// frames in every five seconds). So the tile gives way: one whose draw
    /// is followed by a late frame twice is left undrawn for a second, then
    /// two, four, eight ([`TILE_REST_SECS`]) for as long as its draws keep
    /// making frames late; the rest is halved each time one does not. Its
    /// tile shows its last picture meanwhile; cued, or on air, it is drawn
    /// every frame as ever — and nothing is held against it any more.
    pub frame_started_late: Option<bool>,
    /// How many frames back the frame is whose work on the GPU a frame
    /// waits for before it starts (the app's frames in flight: 1, or 2–3
    /// with frames drawn ahead), set by the app with `frame_started_late`:
    /// a frame that started late waited for THAT frame's work, and it is
    /// the tiles drawn in that one it is laid to — not those of the frames
    /// between, which would rest for a heavy one's draw while it went on.
    pub frames_in_flight: u32,
    /// The off-air channels drawn on their tile's turn in each of the last
    /// frames not yet told of (see `frames_in_flight`), the oldest first,
    /// by UUID.
    tiled: std::collections::VecDeque<Vec<String>>,
    /// The frames in flight `tiled` was last counted back by: changed, what
    /// it holds is let go — its frames no longer are where they are looked
    /// for.
    tiled_back: usize,
    /// The channels whose tiles give way (see `frame_started_late`), by UUID.
    tile_rests: std::collections::HashMap<String, TileRest>,
    /// How each channel was drawn in the last frame, by index (see
    /// [`Drawn`]).
    drawn_as: Vec<Drawn>,
    /// Draw each deck only where the opaque decks over it leave it showing
    /// (see [`crate::renderer::region`]). On by default; off draws every
    /// deck whole, as before, for comparing the two.
    pub draw_visible_parts: bool,
    /// Draw a layer that is only its live source placed straight onto its
    /// channel from that source (see `Channel::direct_layers`); off for
    /// comparing (`SetCompositor`).
    pub direct_layers: bool,
    /// Draw a channel's blend-unit layers in one pass (see
    /// `Channel::merge_layer_passes`); off for comparing.
    pub merge_layer_passes: bool,
    /// Draw a deck on Auto less often while the decks together run over a
    /// frame's time (see `channel::auto_draws`), and then no covered deck
    /// again for its thumbnail — one not drawn yet is drawn all the same
    /// (see `channel::thumbnail_pick`). On in a show;
    /// off in a test build (see [`slow_layers_less_often_by_default`]), and
    /// off for comparing — a deck's own Rate, and leaving out what is not
    /// seen, are as ever.
    pub slow_layers_less_often: bool,
    /// Leave a channel nothing of which shows — a lower third that is off —
    /// undrawn, and off Main's layers, once it is drawn clear (see
    /// `Channel::blank`); off draws it every frame, for comparing
    /// (`SetCompositor`).
    pub skip_blank_channels: bool,
    /// Keep a lower third or a text standing still — a name on air, a text
    /// shown, nothing of it moving — as it is drawn (see
    /// `Deck::still_frame`); off draws it every frame, for comparing
    /// (`SetCompositor`).
    pub keep_still_text: bool,
    /// Keep a clip's frame while the clip gives no new one — paused, or
    /// between two of its frames in a show running faster (see
    /// `Deck::still_frame`); off draws it every frame, for comparing
    /// (`SetCompositor`).
    pub keep_still_clips: bool,
    /// Keep an input's picture while nothing it is made of changes (see
    /// `Channel::keep_still_inputs`); off puts it together every frame,
    /// for comparing (`SetCompositor`).
    pub keep_still_inputs: bool,
    /// Draw Main's bottom layer and each over it the blend unit composites
    /// (Normal, Add, Screen, a dissolve's sum) in one render pass, which
    /// loads and stores Main once — not once a layer (as
    /// `Channel::merge_layer_passes` does for a channel's decks); off draws
    /// each in a pass of its own, for comparing (`SetCompositor`).
    pub merge_main_passes: bool,
    /// Render passes the last frame's blend-unit layers of Main took (tests).
    pub(crate) main_passes: u32,
    /// Main that is one input, whole — at full level, with no master effect,
    /// tone map, LUT or tap of Main after it — is that input's picture, so
    /// hand that out as Main's (`composite_view`) and draw nothing: the pass
    /// that copied it, over the whole frame, saved every frame the show is
    /// one input with nothing over it. Off draws the pass, for comparing
    /// (`SetCompositor`).
    pub pass_main_through: bool,
    /// The input's picture handed out as Main's since the last frame, when
    /// that one was passed through (see `pass_main_through`).
    main_through: Option<(wgpu::Texture, wgpu::TextureView)>,
    /// Decks whose thumbnails the control window drew last frame, by UUID
    /// (see `Channel::previewed`).
    pub previewed_decks: Vec<String>,
    /// The order channels render in this frame, set by `prepare_taps`: a
    /// channel shown in another renders before it, so the other shows this
    /// frame's picture. Channel order everywhere else is unchanged.
    render_order: Vec<usize>,
    /// The channels each channel's decks show (taps, a presenter view's
    /// slides), set by `prepare_taps`: a channel drawn for what it shows
    /// draws them too.
    tap_shows: Vec<Vec<usize>>,
    /// Channels read the frame before (a loop: one showing itself, or two
    /// each other), set by `prepare_taps`: drawn every frame, their two
    /// pictures swapped each frame.
    tap_loops: std::collections::HashSet<usize>,

    /// GPU performance profiling: when > 0, insert device.poll(Wait) between
    /// GPU work stages to measure actual GPU drain time per category.
    /// Auto-decrements each frame until 0 (self-disabling).
    pub perf_profile_frames: u32,

    /// GPU timestamp query set (128 queries = 64 deck measurements)
    pub(crate) query_set: Option<wgpu::QuerySet>,
    /// Buffer for resolving query results (`QUERY_RESOLVE` | `COPY_SRC`)
    resolve_buffer: Option<wgpu::Buffer>,
    /// Double-buffered staging buffers for readback (`COPY_DST` | `MAP_READ`)
    staging_buffers: Option<[wgpu::Buffer; 2]>,
    /// Which staging buffer to write next (alternates 0/1)
    staging_index: usize,
    /// Nanoseconds per timestamp tick (from `queue.get_timestamp_period()`)
    timestamp_period: f32,
    /// Per-deck GPU times from the previous frame: (`ch_idx`, `deck_idx`) -> microseconds
    pub(crate) last_frame_gpu_times: std::collections::HashMap<(usize, usize), f32>,
    /// Timing allocations from the frame whose results are in the readable staging buffer
    prev_timing_allocations: Vec<(usize, usize, u32, u32)>,
    /// Index of the staging buffer whose `map_async` has completed (ready to read).
    /// `usize::MAX` means no buffer is pending/ready. Set by the `map_async` callback.
    staging_mapped_idx: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// True while a timing-staging `map_async` is outstanding — from the moment it
    /// is *issued* until the read path consumes and unmaps the buffer. Gates the
    /// resolve/readback path so at most one map is ever in flight. The callback
    /// only sets `staging_mapped_idx` later, so relying on that alone would let a
    /// second `map_async` be issued during the pending window, leaving a buffer
    /// permanently mapped and crashing the next submit with "still mapped".
    timing_map_inflight: bool,
}

impl Mixer {
    /// Create a new mixer with two default channels (A and B)
    ///
    /// # Errors
    ///
    /// Returns an error if any of the composite/blit/tonemap/LUT pipelines fail to
    /// build on the given GPU device, or if either default channel cannot be created.
    pub fn new(context: &GpuContext, width: u32, height: u32) -> Result<Self> {
        let composite_texture = context.create_compositing_texture(width, height);
        let composite_view = composite_texture.create_view(&wgpu::TextureViewDescriptor::default());

        // 1x1 and never resized: it is sampled across whatever target uses it.
        let black_view = context
            .create_compositing_texture(1, 1)
            .create_view(&wgpu::TextureViewDescriptor::default());

        let effect_ping_texture = context.create_compositing_texture(width, height);
        let effect_ping_view =
            effect_ping_texture.create_view(&wgpu::TextureViewDescriptor::default());

        let composite_pipeline =
            CompositeBlitPipeline::new(&context.device, context.compositing_format)?;
        // Channel composites are premultiplied-alpha (coverage baked into RGB by
        // the channel's straight-over deck compositing). Blending them into the
        // mixer therefore uses PREMULTIPLIED_ALPHA_BLENDING (src factor One), not
        // ALPHA_BLENDING (src factor SrcAlpha) which would re-apply coverage and
        // darken partial-opacity channels by an extra factor of their own alpha.
        // See /spec/linear-light-compositing.md.
        let blit_pipeline = BlitPipeline::with_blend(
            &context.device,
            context.compositing_format,
            wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
        )?;
        let add_pipeline = BlitPipeline::with_blend(
            &context.device,
            context.compositing_format,
            crate::renderer::blit::ADD_BLENDING,
        )?;
        let screen_pipeline = BlitPipeline::with_blend(
            &context.device,
            context.compositing_format,
            crate::renderer::blit::SCREEN_BLENDING,
        )?;
        let sum_pipeline = BlitPipeline::with_blend(
            &context.device,
            context.compositing_format,
            crate::renderer::blit::SUM_BLENDING,
        )?;
        let tonemap_pipeline = TonemapPipeline::new(&context.device, context.compositing_format)?;
        let lut_pipeline = LutPipeline::new(&context.device, context.compositing_format)?;

        // Create two default channels
        let channel_0 = Channel::new("Ch 0".to_string(), context, width, height)?;
        let channel_1 = Channel::new("Ch 1".to_string(), context, width, height)?;

        let now = std::time::Instant::now();
        Ok(Self {
            channels: vec![channel_0, channel_1],
            next_channel_index: 2, // Ch 0, Ch 1 already used
            crossfader: 0.0,
            mix_mode: MixMode::Layered,
            main: MainProgram::default(),
            auto_crossfade: None,
            beat_sync_crossfade: None,
            modulation: ModulationEngine::new(),
            macros: MacroBank::new(),
            arrangement: None,
            arrangement_blacked_out: false,
            start_time: now,
            timebases: crate::timebase::TimebaseResolver::new(),
            last_render_time: now,
            composite_texture,
            composite_view,
            black_view,
            black_cleared: std::sync::atomic::AtomicBool::new(false),
            effect_ping_texture,
            effect_ping_view,
            master_tap: None,
            bus_taps: std::collections::HashMap::new(),
            bus_labels: Vec::new(),
            taps_filtered_as_coded: taps_filtered_as_coded_of(
                std::env::var("NIDA_TAPS_CODED").ok().as_deref(),
            ),
            coded_copy: None,
            master_effects: Vec::new(),
            frame_count: 0,
            gpu_load_ratio: 1.0,
            gpu_utilization: 0.0,
            composite_pipeline,
            blit_pipeline,
            add_pipeline,
            screen_pipeline,
            sum_pipeline,
            tonemap_pipeline,
            tonemap_mode: TonemapMode::default(),
            lut_pipeline,
            active_lut: None,
            active_transition: None,
            main_transitions: main_transition::MainTransitions::new(context)?,
            transition_sequences: Vec::new(),
            sub_mix_cache: std::collections::HashMap::new(),
            tonemapped_channel_cache: std::collections::HashMap::new(),
            perf_profile_frames: 0,
            decks_shown_alone: Vec::new(),
            frame_timing: FrameTiming::default(),
            tile_previews: false,
            tile_channels: Vec::new(),
            kept_ready: Vec::new(),
            drawn_on: std::collections::HashMap::new(),
            frame_started_late: None,
            frames_in_flight: 1,
            tiled: std::collections::VecDeque::new(),
            tiled_back: 1,
            tile_rests: std::collections::HashMap::new(),
            drawn_as: Vec::new(),
            draw_visible_parts: true,
            direct_layers: true,
            merge_layer_passes: true,
            slow_layers_less_often: slow_layers_less_often_by_default(),
            skip_blank_channels: true,
            keep_still_text: true,
            keep_still_clips: true,
            keep_still_inputs: true,
            merge_main_passes: true,
            main_passes: 0,
            pass_main_through: true,
            main_through: None,
            previewed_decks: Vec::new(),
            render_order: Vec::new(),
            tap_shows: Vec::new(),
            tap_loops: std::collections::HashSet::new(),
            query_set: if context.timestamp_supported {
                Some(context.device.create_query_set(&wgpu::QuerySetDescriptor {
                    label: Some("GPU Timing QuerySet"),
                    ty: wgpu::QueryType::Timestamp,
                    count: 128,
                }))
            } else {
                None
            },
            resolve_buffer: if context.timestamp_supported {
                Some(context.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("GPU Timing Resolve"),
                    size: 128 * 8, // 128 queries * 8 bytes each
                    usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                }))
            } else {
                None
            },
            staging_buffers: if context.timestamp_supported {
                Some([
                    context.device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("GPU Timing Staging 0"),
                        size: 128 * 8,
                        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                        mapped_at_creation: false,
                    }),
                    context.device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("GPU Timing Staging 1"),
                        size: 128 * 8,
                        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                        mapped_at_creation: false,
                    }),
                ])
            } else {
                None
            },
            staging_index: 0,
            timestamp_period: if context.timestamp_supported {
                context.queue.get_timestamp_period()
            } else {
                0.0
            },
            last_frame_gpu_times: std::collections::HashMap::new(),
            prev_timing_allocations: Vec::new(),
            staging_mapped_idx: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(
                usize::MAX,
            )),
            timing_map_inflight: false,
        })
    }

    /// Resize mixer and all channel textures
    pub fn resize(&mut self, context: &GpuContext, width: u32, height: u32) {
        self.composite_texture = context.create_compositing_texture(width, height);
        self.composite_view = self
            .composite_texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        self.effect_ping_texture = context.create_compositing_texture(width, height);
        self.effect_ping_view = self
            .effect_ping_texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        self.main_transitions.resized();
        // Main's own, at the new size, until the next frame is drawn.
        self.main_through = None;

        // Tap targets are dropped rather than resized; `sync_tap_targets`
        // reallocates them at the new size on the next frame.
        self.master_tap = None;
        for channel in &mut self.channels {
            channel.resize(context, width, height);
        }
        self.sub_mix_cache.clear();
        self.tonemapped_channel_cache.clear();
    }

    /// The buses' pictures of the frame before, each with its size, and
    /// every bus's name: what the decks tapping a bus show and are named
    /// after this frame. Before [`Self::prepare_taps`].
    pub fn set_bus_taps(
        &mut self,
        taps: std::collections::HashMap<String, (wgpu::TextureView, (u32, u32))>,
        labels: Vec<(String, String)>,
    ) {
        self.bus_taps = taps;
        self.bus_labels = labels;
    }

    /// The channel whose UUID is what bus `bus` is written under in a show's
    /// file (`bus:` and the bus's), where there is one. No channel Nida
    /// makes has such a UUID; a show's file put together by hand may, and a
    /// layer written so is then that CHANNEL's — as the Nida before this
    /// has it, which knows no layer of a bus.
    pub fn channel_named_as_bus(&self, bus: &str) -> Option<String> {
        self.channels
            .iter()
            .map(Channel::uuid)
            .find(|uuid| uuid.strip_prefix(crate::scene::BUS_WRITTEN_AS_A_CHANNEL) == Some(bus))
            .map(str::to_string)
    }

    /// Layers read as a bus's whose "bus" is such a channel
    /// (`channel_named_as_bus`) are that channel's. Before anything binds:
    /// a show opened, a preset loaded, a layer pasted all pass here.
    fn taps_of_channels_named_as_buses(&mut self) {
        let prefix = crate::scene::BUS_WRITTEN_AS_A_CHANNEL;
        let named: Vec<String> = self
            .channels
            .iter()
            .map(Channel::uuid)
            .filter(|uuid| uuid.starts_with(prefix))
            .map(str::to_string)
            .collect();
        if named.is_empty() {
            return;
        }
        for slot in self.channels.iter_mut().flat_map(|ch| &mut ch.decks) {
            let Some(tap) = slot.deck.tap.as_mut() else {
                continue;
            };
            if let crate::deck::TapSource::Bus(bus) = &tap.source {
                let channel = named
                    .iter()
                    .find(|uuid| uuid.strip_prefix(prefix) == Some(bus.as_str()));
                if let Some(channel) = channel {
                    tap.source = crate::deck::TapSource::Channel(channel.clone());
                }
            }
        }
    }

    /// Layers that show an input scaled filter its copy as code values,
    /// or — not `coded` — its light: from the next frame.
    #[cfg(test)]
    pub(crate) fn filter_taps_as_coded(&mut self, coded: bool) {
        self.taps_filtered_as_coded = coded;
    }

    /// The buses some deck taps, each once, in the order first met.
    pub fn tapped_buses(&self) -> Vec<String> {
        let mut buses: Vec<String> = Vec::new();
        for slot in self.channels.iter().flat_map(|ch| &ch.decks) {
            if let Some(crate::deck::TapSource::Bus(uuid)) = slot.deck.tap.as_ref().map(|t| &t.source) {
                if !buses.contains(uuid) {
                    buses.push(uuid.clone());
                }
            }
        }
        buses
    }

    /// Resolve every tap deck for this frame, and the order channels render
    /// in.
    ///
    /// A deck showing another channel reads that channel's picture of this
    /// frame: the channel is rendered before the one the deck sits in. Where
    /// channels show each other round a loop — a channel showing itself, or
    /// two showing each other, a deliberate feedback — one of them has to go
    /// first, and a deck there reads the picture of the frame before, kept in
    /// a second target swapped with the live one, so a read never meets a
    /// write and the loop settles rather than feeding itself within a frame.
    /// The master is composited after every channel, so a master tap is
    /// always the frame before. Must run before any deck renders.
    /// See spec/program-tap.md.
    pub fn prepare_taps(&mut self, context: &GpuContext) {
        self.taps_of_channels_named_as_buses();
        let index: std::collections::HashMap<String, usize> = self
            .channels
            .iter()
            .enumerate()
            .map(|(i, ch)| (ch.uuid().to_string(), i))
            .collect();
        let mut master_tapped = false;
        // Where each Slides layer is: a presenter view of one shows its
        // picture, so draws after it, as a tap does.
        let slides_at: std::collections::HashMap<String, usize> = self
            .channels
            .iter()
            .enumerate()
            .flat_map(|(i, ch)| {
                ch.decks
                    .iter()
                    .filter(|slot| slot.deck.slides().is_some())
                    .map(move |slot| (slot.deck.uuid().to_string(), i))
            })
            .collect();
        // The channels each channel's decks show.
        let mut shows: Vec<Vec<usize>> = vec![Vec::new(); self.channels.len()];
        for (at, channel) in self.channels.iter().enumerate() {
            for slot in &channel.decks {
                if let Some(&shown) = slot
                    .deck
                    .presenter()
                    .and_then(|p| slides_at.get(p.follows()))
                {
                    shows[at].push(shown);
                }
                match slot.deck.tap.as_ref().map(|t| &t.source) {
                    Some(crate::deck::TapSource::MasterProgram) => master_tapped = true,
                    Some(crate::deck::TapSource::Channel(uuid)) => {
                        if let Some(&shown) = index.get(uuid) {
                            shows[at].push(shown);
                        }
                    }
                    // (A bus's picture is the frame before's, whatever the
                    // bus shows: no channel has to render first for it.)
                    Some(crate::deck::TapSource::Bus(_)) | None => {}
                }
            }
        }
        let order = render_order(&shows);
        let mut position = vec![0; order.len()];
        for (place, &ch) in order.iter().enumerate() {
            position[ch] = place;
        }
        // Shown by a channel that renders first, or by itself: the frame
        // before.
        let mut late = std::collections::HashSet::new();
        for (at, shown) in shows.iter().enumerate() {
            for &ch in shown {
                if position[ch] >= position[at] {
                    late.insert(ch);
                }
            }
        }

        // The inputs some layer shows at another size than they are keep a
        // copy of their picture as code values for it (and no other does:
        // the copy is a pass a frame). For a layer that draws after its
        // input this frame: one that reads the picture of the frame
        // before (an input showing itself, two each other) reads it as
        // light, as ever — the copy is one picture, this frame's once the
        // input has drawn, and whatever draws such a layer again later in
        // the frame (a Merge) would find another picture in it than the
        // layer shows. Whether the layer shows in its input or not: muted
        // there, it may be on Main by itself, or feed a bus. A copy new
        // this frame is filled at once from the picture as it stands, and
        // again when the input's picture is next put together: never
        // empty.
        let sizes: Vec<(u32, u32)> = self
            .channels
            .iter()
            .map(|ch| (ch.composite_texture.width(), ch.composite_texture.height()))
            .collect();
        let mut shown_scaled = vec![false; self.channels.len()];
        if self.taps_filtered_as_coded {
            for (at, channel) in self.channels.iter().enumerate() {
                for slot in &channel.decks {
                    let Some(crate::deck::TapSource::Channel(uuid)) = slot.deck.tap.as_ref().map(|t| &t.source)
                    else {
                        continue;
                    };
                    if let Some(&shown) = index.get(uuid) {
                        if position[shown] < position[at]
                            && slot.deck.tap_draws_scaled(sizes[shown], &self.modulation)
                        {
                            shown_scaled[shown] = true;
                        }
                    }
                }
            }
        }
        for (at, channel) in self.channels.iter_mut().enumerate() {
            channel.want_coded(shown_scaled[at]);
            if channel.coded_view().is_none() {
                render::copy_as_coded(context, &mut self.coded_copy, channel);
            }
        }

        self.sync_tap_targets(context, master_tapped, &late);
        for channel in &mut self.channels {
            channel.swap_tap();
        }
        for (at, channel) in self.channels.iter_mut().enumerate() {
            channel.tapped = shows.iter().any(|shown| shown.contains(&at));
        }
        self.tap_shows.clone_from(&shows);
        self.tap_loops.clone_from(&late);

        // The copies as they stand: a layer drawn after its input this
        // frame finds this frame's picture in it by then, one drawn before
        // it the picture of the frame before — as each finds the picture.
        let coded: Vec<Option<wgpu::TextureView>> = self
            .channels
            .iter()
            .map(|ch| ch.coded_view().cloned())
            .collect();

        // Cloned up front because binding borrows the channels mutably and so
        // cannot also read the channel that is being tapped.
        let master_view = self.master_tap.as_ref().map(|(_, v)| v.clone());
        let live: Vec<wgpu::TextureView> = self
            .channels
            .iter()
            .map(|ch| ch.composite_view.clone())
            .collect();
        let before: Vec<Option<wgpu::TextureView>> = self
            .channels
            .iter()
            .map(|ch| ch.tap_view().cloned())
            .collect();
        // And which picture each holds, as it will stand when the channel
        // showing it is put together: after its own render this frame.
        let pictures: Vec<std::sync::Arc<std::sync::atomic::AtomicU64>> =
            self.channels.iter().map(Channel::picture).collect();
        let labels: Vec<(String, String)> = self
            .channels
            .iter()
            .map(|ch| (ch.uuid().to_string(), ch.name.clone()))
            .collect();

        for (at, channel) in self.channels.iter_mut().enumerate() {
            for slot in &mut channel.decks {
                let Some(tap) = slot.deck.tap.as_ref() else {
                    continue;
                };
                // Which picture it shows is told only of a channel drawn
                // before this one: Main's, or one a frame late, is not.
                let mut picture = None;
                // A bus's picture is as large as the bus's region, which
                // the operator may change: the layer's source is that size.
                let mut size = None;
                // An input shown scaled: its copy as code values.
                let mut read_coded = None;
                let (view, label) = match &tap.source {
                    crate::deck::TapSource::MasterProgram => {
                        (master_view.clone(), "Master Program".to_string())
                    }
                    crate::deck::TapSource::Bus(uuid) => {
                        let of_the_bus = self.bus_taps.get(uuid);
                        size = of_the_bus.map(|(_, size)| *size);
                        (
                            of_the_bus.map(|(view, _)| view.clone()),
                            tap.source.label(&labels, &self.bus_labels),
                        )
                    }
                    crate::deck::TapSource::Channel(uuid) => {
                        let view = index.get(uuid).and_then(|&ch| {
                            let scaled = shown_scaled[ch]
                                && slot.deck.tap_draws_scaled(sizes[ch], &self.modulation);
                            if position[ch] < position[at] {
                                picture = Some(std::sync::Arc::clone(&pictures[ch]));
                                read_coded = coded[ch].clone().filter(|_| scaled);
                                Some(live[ch].clone())
                            } else {
                                // (The frame before's: as light, see above.)
                                before[ch].clone()
                            }
                        });
                        (view, tap.source.label(&labels, &self.bus_labels))
                    }
                };
                if let Some((width, height)) = size {
                    slot.deck.set_external_source_size(width, height);
                }
                // (Nothing of it without the picture itself: a deck draws
                // from the copy where it has both.)
                slot.deck.external_source_coded_view = read_coded.filter(|_| view.is_some());
                slot.deck.external_source_view = view;
                slot.deck.tapped_picture = picture;
                // Renaming a channel has to move the tap deck's label with it,
                // and this is the only place that sees both.
                let name = format!("🔁 {label}");
                if slot.deck.source_name() != name {
                    slot.deck.set_source_name(name);
                }
            }
        }
        self.render_order = order;
    }

    /// The order channels render in: `render_order` when it covers them all,
    /// else as they stand.
    pub(crate) fn channel_render_order(&self) -> Vec<usize> {
        if self.render_order.len() == self.channels.len() {
            self.render_order.clone()
        } else {
            (0..self.channels.len()).collect()
        }
    }

    /// Allocate tap targets for exactly the pictures some deck reads a frame
    /// late — the master's, and those of the channels in `late` — and
    /// release the rest. A scene with no taps, or whose taps all read this
    /// frame's picture, therefore allocates nothing.
    fn sync_tap_targets(
        &mut self,
        context: &GpuContext,
        master_tapped: bool,
        late: &std::collections::HashSet<usize>,
    ) {
        let width = self.composite_texture.width();
        let height = self.composite_texture.height();

        if master_tapped {
            if self.master_tap.is_none() {
                let tex = context.create_compositing_texture(width, height);
                let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
                self.master_tap = Some((tex, view));
            }
        } else {
            self.master_tap = None;
        }

        for (at, channel) in self.channels.iter_mut().enumerate() {
            if late.contains(&at) {
                channel.ensure_tap(context, width, height);
            } else {
                channel.clear_tap();
            }
        }
    }

    /// True when no tap target is allocated anywhere. Used by tests to pin the
    /// "free when unused" guarantee.
    pub fn has_no_tap_targets(&self) -> bool {
        self.master_tap.is_none() && self.channels.iter().all(|c| c.tap_view().is_none())
    }

    /// Clear the sub-mix texture cache (e.g. after resolution change).
    /// A view that always reads black. See the `black_view` field docs.
    pub fn black_view(&self) -> &wgpu::TextureView {
        &self.black_view
    }

    /// Whether the black source has been cleared (see `clear_black_source`).
    pub(crate) fn black_source_cleared(&self) -> bool {
        self.black_cleared
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Clear the black source, so it reads black rather than undefined (or
    /// wgpu's transparent zero) — once is enough: nothing else writes it.
    /// Cleared every frame, it was a pass of its own each frame, and a pass
    /// costs the GPU ~0.15 ms however little it draws (measured,
    /// `renderer::gpu_time`).
    pub(crate) fn clear_black_source(&self, encoder: &mut wgpu::CommandEncoder) {
        self.black_cleared
            .store(true, std::sync::atomic::Ordering::Relaxed);
        encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("Clear black source"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &self.black_view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
    }

    pub fn clear_sub_mix_cache(&mut self) {
        self.sub_mix_cache.clear();
    }

    /// Get the tonemapped view for a channel, if available.
    /// Returns None in Bypass mode or if the channel isn't used as a direct source.
    pub fn get_tonemapped_channel_view(&self, ch_idx: usize) -> Option<&wgpu::TextureView> {
        self.tonemapped_channel_cache.get(&ch_idx).map(|(_, v)| v)
    }

    /// Start GPU performance profiling for the next N frames.
    /// Inserts device.poll(Wait) between GPU stages to measure actual GPU
    /// execution time per category. Logs every frame (not every 120).
    pub fn start_perf_profile(&mut self, frames: u32) {
        self.perf_profile_frames = frames;
        log::info!("[PERF_PROFILE] Starting GPU profiling for {frames} frames");
    }

    /// Add a master effect
    pub fn add_master_effect(&mut self, effect: Effect) {
        self.master_effects.push(effect);
    }

    /// Remove a master effect by index
    pub fn remove_master_effect(&mut self, index: usize) -> bool {
        if index < self.master_effects.len() {
            self.master_effects.remove(index);
            true
        } else {
            false
        }
    }

    /// Add a new channel with an auto-generated name (C, D, E, ...)
    ///
    /// # Errors
    ///
    /// Returns an error if the new channel's GPU pipelines cannot be created.
    pub fn add_channel(&mut self, context: &GpuContext, width: u32, height: u32) -> Result<usize> {
        let name = channel_name(self.next_channel_index);
        self.next_channel_index += 1;
        let channel = Channel::new(name, context, width, height)?;
        let idx = self.channels.len();
        self.channels.push(channel);
        log::info!("Added channel {} (index {})", self.channels[idx].name, idx);
        Ok(idx)
    }

    /// Remove a channel by index. Returns true if removed.
    /// Cannot remove below 2 channels (minimum A and B).
    pub fn remove_channel(&mut self, index: usize) -> bool {
        if self.channels.len() <= 2 || index >= self.channels.len() {
            return false;
        }
        let name = self.channels[index].name.clone();
        self.channels.remove(index);
        log::info!("Removed channel {name} (was index {index})");
        true
    }

    /// How the channel at `index` was drawn in the last frame (see
    /// [`Drawn`]); not at all, before the first.
    pub fn drawn_as(&self, index: usize) -> Drawn {
        self.drawn_as.get(index).copied().unwrap_or_default()
    }

    /// The channels whose tiles are left undrawn now, by index: their draws
    /// made frames start late (see `Mixer::frame_started_late`).
    pub fn tiles_resting(&self) -> Vec<usize> {
        let frame = self.frame_count;
        self.channels
            .iter()
            .enumerate()
            .filter(|(_, ch)| {
                self.tile_rests
                    .get(ch.uuid())
                    .is_some_and(|rest| rest.resting(frame))
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// Get a reference to channel by index
    pub fn channel(&self, index: usize) -> Option<&Channel> {
        self.channels.get(index)
    }

    /// Get a mutable reference to channel by index
    pub fn channel_mut(&mut self, index: usize) -> Option<&mut Channel> {
        self.channels.get_mut(index)
    }

    // ── Accessor methods ─────────────────────────────────────────────

    /// Read-only access to all channels.
    pub fn channels(&self) -> &[Channel] {
        &self.channels
    }

    /// Mutable access to all channels.
    pub fn channels_mut(&mut self) -> &mut Vec<Channel> {
        &mut self.channels
    }

    /// Push this frame's transport to every video deck's decode thread.
    pub fn publish_video_chase(
        &self,
        sample: crate::video::VideoChaseBroadcast,
        discontinuity: bool,
    ) {
        for channel in &self.channels {
            for slot in &channel.decks {
                slot.deck.publish_video_chase(sample, discontinuity);
            }
        }
    }

    /// Number of channels.
    pub fn channel_count(&self) -> usize {
        self.channels.len()
    }

    /// A channel's fader as the frame sees it: the stored position with any
    /// modulation on `ch_<uuid>:opacity` applied.
    ///
    /// The stored value is left alone, the way every other modulated parameter
    /// works. A deck's opacity is the exception rather than the model here: the
    /// arrangement overwrites it because regions compile into that same field
    /// and residency reads it back. See /spec/modulation.md § Parameter
    /// Addressing.
    pub fn channel_opacity(&self, index: usize) -> f32 {
        let Some(channel) = self.channels.get(index) else {
            return 0.0;
        };
        if !self.modulation.has_modulation_for_any() {
            return channel.opacity;
        }
        let key = crate::arrangement::channel_opacity_param_key(channel.uuid());
        let resolved = self.modulation.resolve(&key, None);
        (resolved.absolute.unwrap_or(channel.opacity) + resolved.additive).clamp(0.0, 1.0)
    }

    /// Current crossfader position (0.0 = Ch 0, 1.0 = Ch 1).
    pub fn crossfader(&self) -> f32 {
        self.crossfader
    }

    /// How the master is made.
    pub fn mix_mode(&self) -> MixMode {
        self.mix_mode
    }

    pub fn set_mix_mode(&mut self, mode: MixMode) {
        self.mix_mode = mode;
    }

    /// What is on Main, and its overlays.
    pub fn main(&self) -> &MainProgram {
        &self.main
    }

    pub fn main_mut(&mut self) -> &mut MainProgram {
        &mut self.main
    }

    /// Whether a Main source names a channel or deck in this scene.
    pub fn main_source_exists(&self, source: &MainSource) -> bool {
        match source {
            MainSource::Black => true,
            MainSource::Channel(uuid) => self.find_channel_by_uuid(uuid).is_some(),
            MainSource::Deck(uuid) => self.find_deck_by_uuid(uuid).is_some(),
        }
    }

    /// In [`MixMode::Program`], how much of each channel reaches the master:
    /// 1 for the one on Main (or holding the deck on Main, or either side of
    /// a fade), an overlay's level times its fader, 0 for the rest. Decides
    /// which channels render at all.
    fn program_weights(&self) -> Vec<f32> {
        let on_air = |ch: &Channel| {
            let holds = |source: &MainSource| match source {
                MainSource::Black => false,
                MainSource::Channel(uuid) => ch.uuid() == uuid,
                MainSource::Deck(uuid) => ch.decks.iter().any(|d| d.deck.uuid() == uuid),
            };
            holds(&self.main.program) || self.main.fade.as_ref().is_some_and(|f| holds(&f.from))
        };
        self.channels
            .iter()
            .enumerate()
            .map(|(i, ch)| {
                if on_air(ch) {
                    1.0
                } else if ch.overlay {
                    self.main.overlay_level(ch.uuid()) * self.channel_opacity(i)
                } else {
                    0.0
                }
            })
            .collect()
    }

    /// The transition shader Main's chosen transition needs and has not
    /// got — for the app, which holds the shader library, to give it — and
    /// its name in the library.
    pub fn main_transition_shader_wanted(&self) -> Option<(MainTransition, &'static str)> {
        // The take running first, then the one chosen for the next.
        let running = self.main.fade.as_ref().map(|f| f.transition);
        running
            .into_iter()
            .chain(std::iter::once(self.main.transition))
            .find_map(|transition| {
                let name = transition.shader_name()?;
                (!self.main_transitions.shaders.contains_key(&transition)
                    && !self.main_transitions.refused.contains(&transition))
                .then_some((transition, name))
            })
    }

    /// Give Main's `transition` its shader, compiled; one missing from the
    /// library, or that will not compile, is not asked for again — the
    /// transition is then a fade.
    ///
    /// # Errors
    ///
    /// When the shader is missing or will not compile.
    pub fn set_main_transition_shader(
        &mut self,
        context: &GpuContext,
        transition: MainTransition,
        shader: Option<crate::isf::ISFShader>,
    ) -> anyhow::Result<()> {
        let compiled = shader
            .ok_or_else(|| anyhow::anyhow!("not in the shader library"))
            .and_then(|shader| TransitionEffect::compile(context, shader));
        match compiled {
            Ok(effect) => {
                self.main_transitions.shaders.insert(transition, effect);
                Ok(())
            }
            Err(e) => {
                self.main_transitions.refused.insert(transition);
                Err(e)
            }
        }
    }

    /// How strongly each channel shows in the master now: Main's on-air,
    /// fading and overlay channels in Main mode; each at its fader, the
    /// crossfader between two, in the layered mix.
    pub fn channel_weights(&self) -> Vec<f32> {
        if self.mix_mode == MixMode::Program {
            return self.program_weights();
        }
        if self.channels.len() == 2 {
            return vec![
                (1.0 - self.crossfader) * self.channel_opacity(0),
                self.crossfader * self.channel_opacity(1),
            ];
        }
        (0..self.channels.len())
            .map(|i| self.channel_opacity(i))
            .collect()
    }

    /// Read-only access to the auto-crossfade state.
    pub fn auto_crossfade(&self) -> Option<&AutoCrossfade> {
        self.auto_crossfade.as_ref()
    }

    /// Read-only access to master effects.
    pub fn master_effects(&self) -> &[Effect] {
        &self.master_effects
    }

    /// Mutable access to master effects.
    pub fn master_effects_mut(&mut self) -> &mut Vec<Effect> {
        &mut self.master_effects
    }

    /// Every UUID currently answering to something: channels, decks, effects on
    /// all three tiers, and modulation sources.
    ///
    /// Restoring a config that names one of these would put two entities behind
    /// one address, since resolution takes the first match. See
    /// /spec/clipboard.md § Paste reidentifies.
    pub fn uuids_in_use(&self) -> std::collections::HashSet<String> {
        let mut live = std::collections::HashSet::new();
        for channel in &self.channels {
            live.insert(channel.uuid().to_string());
            for effect in &channel.effects {
                live.insert(effect.uuid().to_string());
            }
            for slot in &channel.decks {
                live.insert(slot.deck.uuid().to_string());
                for effect in &slot.deck.effects {
                    live.insert(effect.uuid().to_string());
                }
            }
        }
        for effect in &self.master_effects {
            live.insert(effect.uuid().to_string());
        }
        for entry in &self.modulation.sources {
            live.insert(entry.uuid.clone());
        }
        live
    }

    /// Read-only access to the modulation engine.
    pub fn modulation(&self) -> &ModulationEngine {
        &self.modulation
    }

    /// Mutable access to the modulation engine.
    pub fn modulation_mut(&mut self) -> &mut ModulationEngine {
        &mut self.modulation
    }

    /// Read-only access to the macro bank.
    pub fn macros(&self) -> &MacroBank {
        &self.macros
    }

    /// Mutable access to the macro bank.
    pub fn macros_mut(&mut self) -> &mut MacroBank {
        &mut self.macros
    }

    /// Read-only access to the active transition effect.
    pub fn active_transition(&self) -> Option<&TransitionEffect> {
        self.active_transition.as_ref()
    }

    /// Read-only access to transition sequences.
    pub fn transition_sequences(&self) -> &[TransitionSequence] {
        &self.transition_sequences
    }

    /// Mutable access to transition sequences.
    pub fn transition_sequences_mut(&mut self) -> &mut Vec<TransitionSequence> {
        &mut self.transition_sequences
    }

    /// The composited output texture view (post-crossfade, post-master-effects, post-tonemap).
    ///
    /// The one input's own picture when the last frame passed it through
    /// (see `pass_main_through`): ask every frame, do not keep it.
    pub fn composite_view(&self) -> &wgpu::TextureView {
        self.main_through
            .as_ref()
            .map_or(&self.composite_view, |(_, view)| view)
    }

    /// Whether the last frame handed one input's picture out as Main's
    /// (see `pass_main_through`).
    pub fn main_passed_through(&self) -> bool {
        self.main_through.is_some()
    }

    /// The composited output texture (post-crossfade, post-master-effects, post-tonemap).
    ///
    /// Same target as [`Self::composite_view`], exposed as the `Texture` so
    /// callers can `copy_texture_to_buffer` for GPU readback. The texture is
    /// created with `COPY_SRC` (see `GpuContext::create_compositing_texture`).
    /// Used by render-correctness tests (see /spec/render-testing.md).
    pub fn composite_texture(&self) -> &wgpu::Texture {
        self.main_through
            .as_ref()
            .map_or(&self.composite_texture, |(texture, _)| texture)
    }

    /// Current tonemap mode.
    pub fn tonemap_mode(&self) -> TonemapMode {
        self.tonemap_mode
    }

    /// Set tonemap mode and update GPU uniform.
    pub fn set_tonemap_mode(&mut self, queue: &wgpu::Queue, mode: TonemapMode) {
        self.tonemap_mode = mode;
        self.tonemap_pipeline.set_mode(queue, mode);
    }

    /// Load a LUT from a parsed file and upload to GPU.
    pub fn load_lut(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        parsed: &crate::renderer::lut::ParsedLut,
        filename: String,
    ) {
        self.active_lut = Some(LoadedLut::from_parsed(device, queue, parsed, filename));
    }

    /// Unload the active LUT.
    pub fn unload_lut(&mut self) {
        self.active_lut = None;
    }

    /// Get the active LUT filename (if any).
    pub fn active_lut_filename(&self) -> Option<&str> {
        self.active_lut.as_ref().map(|l| l.filename.as_str())
    }

    /// Whether a LUT is currently active.
    pub fn has_active_lut(&self) -> bool {
        self.active_lut.is_some()
    }

    /// GPU utilization % (0–100), smoothed. Based on GPU timestamp data
    /// (sum of per-deck GPU costs / frame budget).
    pub fn gpu_utilization(&self) -> f32 {
        self.gpu_utilization
    }

    // ── UUID lookup helpers ────────────────────────────────────────────

    /// Find a mutable deck slot by deck UUID. Returns (`channel_index`, `deck_index`) if found.
    pub fn find_deck_by_uuid(&self, uuid: &str) -> Option<(usize, usize)> {
        for (ch_idx, ch) in self.channels.iter().enumerate() {
            for (dk_idx, slot) in ch.decks.iter().enumerate() {
                if slot.deck.uuid() == uuid {
                    return Some((ch_idx, dk_idx));
                }
            }
        }
        None
    }

    /// Find a channel index by channel UUID.
    pub fn find_channel_by_uuid(&self, uuid: &str) -> Option<usize> {
        self.channels.iter().position(|ch| ch.uuid() == uuid)
    }

    /// Locate an effect by UUID anywhere in the mixer — deck chains, channel
    /// chains, or the master chain. Effect UUIDs are globally unique, so the
    /// UUID alone determines both the owner and the position.
    pub fn find_effect_by_uuid(&self, uuid: &str) -> Option<EffectLocation> {
        for (ch_idx, ch) in self.channels.iter().enumerate() {
            for (dk_idx, slot) in ch.decks.iter().enumerate() {
                if let Some(fx_idx) = slot.deck.effects.iter().position(|e| e.uuid() == uuid) {
                    return Some(EffectLocation::Deck {
                        channel_idx: ch_idx,
                        deck_idx: dk_idx,
                        effect_idx: fx_idx,
                    });
                }
            }
            if let Some(fx_idx) = ch.effects.iter().position(|e| e.uuid() == uuid) {
                return Some(EffectLocation::Channel {
                    channel_idx: ch_idx,
                    effect_idx: fx_idx,
                });
            }
        }
        self.master_effects
            .iter()
            .position(|e| e.uuid() == uuid)
            .map(|effect_idx| EffectLocation::Master { effect_idx })
    }

    /// Mutable access to the effect chain that owns `location`, paired with the
    /// effect's index within it.
    pub fn effect_chain_at_mut(&mut self, location: EffectLocation) -> (&mut Vec<Effect>, usize) {
        match location {
            EffectLocation::Deck {
                channel_idx,
                deck_idx,
                effect_idx,
            } => (
                &mut self.channels[channel_idx].decks[deck_idx].deck.effects,
                effect_idx,
            ),
            EffectLocation::Channel {
                channel_idx,
                effect_idx,
            } => (&mut self.channels[channel_idx].effects, effect_idx),
            EffectLocation::Master { effect_idx } => (&mut self.master_effects, effect_idx),
        }
    }

    /// Read-only access to a single effect by resolved location.
    pub fn effect_at(&self, location: EffectLocation) -> Option<&Effect> {
        match location {
            EffectLocation::Deck {
                channel_idx,
                deck_idx,
                effect_idx,
            } => self
                .channels
                .get(channel_idx)?
                .decks
                .get(deck_idx)?
                .deck
                .effects
                .get(effect_idx),
            EffectLocation::Channel {
                channel_idx,
                effect_idx,
            } => self.channels.get(channel_idx)?.effects.get(effect_idx),
            EffectLocation::Master { effect_idx } => self.master_effects.get(effect_idx),
        }
    }

    /// Mutable access to a single effect by resolved location.
    /// Take every layer's masks that say nothing of how the layer was
    /// placed as drawn on it as it is placed now (see
    /// `Deck::masks_onto_picture`): one just set as it is seen, pasted from
    /// an older show's copy, or restored.
    pub fn masks_onto_picture(&mut self) {
        for channel in &mut self.channels {
            for slot in &mut channel.decks {
                slot.deck.masks_onto_picture(true);
            }
        }
    }

    pub fn effect_at_mut(&mut self, location: EffectLocation) -> Option<&mut Effect> {
        let (chain, idx) = self.effect_chain_at_mut(location);
        chain.get_mut(idx)
    }

    // ── Persistence restore helpers ──────────────────────────────────

    /// Replace all channels (used by persistence restore).
    /// Also updates `next_channel_index` based on the highest "Ch N" name.
    pub fn replace_channels(&mut self, channels: Vec<Channel>) {
        let max_idx = channels
            .iter()
            .filter_map(|ch| {
                ch.name
                    .strip_prefix("Ch ")
                    .and_then(|s| s.parse::<usize>().ok())
            })
            .max()
            .map_or(channels.len(), |n| n + 1);
        self.next_channel_index = max_idx;
        self.channels = channels;
    }

    /// Set the crossfader position directly (used by persistence restore).
    pub fn set_crossfader(&mut self, value: f32) {
        self.crossfader = if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            0.5
        };
    }

    /// Replace the modulation engine (used by persistence restore).
    pub fn set_modulation(&mut self, engine: ModulationEngine) {
        self.modulation = engine;
    }

    /// Replace the macro bank (used by persistence restore).
    pub fn set_macros(&mut self, macros: MacroBank) {
        self.macros = macros;
    }

    /// Read-only access to the arrangement, if this scene has one.
    pub fn arrangement(&self) -> Option<&crate::arrangement::ArrangementConfig> {
        self.arrangement.as_ref()
    }

    /// Whether the arrangement drove every deck it owns to zero this frame
    /// while the transport was running.
    pub fn arrangement_blacked_out(&self) -> bool {
        self.arrangement_blacked_out
    }

    /// The arrangement, created empty if this scene did not have one.
    pub fn arrangement_mut(&mut self) -> &mut crate::arrangement::ArrangementConfig {
        self.arrangement.get_or_insert_with(Default::default)
    }

    /// Recompile one lane's regions onto its opacity envelope, creating the
    /// envelope and its absolute assignment the first time a region appears.
    ///
    /// Regions are the authored form and the envelope is derived, so this must
    /// run after any region edit. Deriving one from the other in the opposite
    /// direction would mean reading regions back out of an arbitrary curve,
    /// which a hand-edited envelope need not resemble.
    ///
    /// Returns the envelope's UUID while the lane has any regions.
    pub fn sync_lane_opacity_envelope(&mut self, deck_uuid: &str) -> Option<String> {
        let key = crate::arrangement::opacity_param_key(deck_uuid);
        let lane = self.arrangement.as_mut()?.lane_mut(deck_uuid)?;
        let breakpoints = crate::arrangement::compile_regions(&lane.regions);

        if breakpoints.is_empty() {
            // The last region was deleted. Dropping the source rather than
            // leaving an empty one behind keeps a Performance-only deck out of
            // the modulation graph entirely.
            if let Some(uuid) = lane.envelopes.remove(&key) {
                self.modulation.remove_source(&uuid);
            }
            return None;
        }

        if let Some(uuid) = lane.envelopes.get(&key).cloned() {
            if self.modulation.set_envelope_breakpoints(&uuid, breakpoints) {
                return Some(uuid);
            }
            // The source went missing (a scene edited elsewhere, or a stale
            // reference); fall through and build a fresh one.
            self.arrangement
                .as_mut()?
                .lane_mut(deck_uuid)?
                .envelopes
                .remove(&key);
            return self.sync_lane_opacity_envelope(deck_uuid);
        }

        let uuid = self
            .modulation
            .add_source(crate::modulation::ModulationSource::envelope(breakpoints));
        self.modulation
            .set_timebase(&uuid, crate::timebase::Timebase::Transport);
        // Absolute: a region *is* the deck's opacity for that span, rather than
        // an offset riding on whatever the fader happened to be left at.
        self.modulation.assign_with_mode(
            &key,
            &uuid,
            1.0,
            None,
            crate::modulation::AssignmentMode::Absolute,
        );
        self.arrangement
            .as_mut()?
            .lane_mut(deck_uuid)?
            .envelopes
            .insert(key, uuid.clone());
        Some(uuid)
    }

    /// Replace the arrangement (used by persistence restore and undo).
    ///
    /// Clears live overrides, because they are session state: reloading a scene
    /// restores full arrangement authority rather than reviving whichever
    /// faders someone had grabbed.
    pub fn set_arrangement(&mut self, arrangement: Option<crate::arrangement::ArrangementConfig>) {
        self.arrangement = arrangement;
        self.modulation.clear_overrides();
    }

    /// Replace transition sequences (used by persistence restore).
    pub fn set_transition_sequences(&mut self, sequences: Vec<TransitionSequence>) {
        self.transition_sequences = sequences;
    }

    /// Set the `next_channel_index` counter (used by persistence restore).
    pub fn set_next_channel_index(&mut self, idx: usize) {
        self.next_channel_index = idx;
    }

    /// Consume the next channel name and advance the counter.
    /// Use this when manually constructing a channel outside of `add_channel`.
    pub fn take_next_channel_name(&mut self) -> String {
        let name = channel_name(self.next_channel_index);
        self.next_channel_index += 1;
        name
    }
}

/// Whether an input shown scaled in another is filtered as its code values
/// (see `Channel::coded_view`), as `NIDA_TAPS_CODED` says (`said`), read
/// once as the mixer is made: it is, but for `0` — filtered as light, as
/// it was before.
fn taps_filtered_as_coded_of(said: Option<&str>) -> bool {
    said.is_none_or(|s| s.trim() != "0")
}

/// Generate a channel name from its index: 0→"Ch 0", 1→"Ch 1", 2→"Ch 2", etc.
fn channel_name(index: usize) -> String {
    format!("Ch {index}")
}

/// Whether `name` is one a channel was given when made ("Ch 25"), not one
/// it was named: its number counts every channel ever made, not where it is.
pub fn is_default_channel_name(name: &str) -> bool {
    name.strip_prefix("Ch ")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The order to render channels in, given the channels each one's decks
/// show: every channel after the ones it shows, otherwise as they stand.
/// Round a loop no order can do that, so the loop's first channel found goes
/// first, and its decks read the others a frame late.
fn render_order(shows: &[Vec<usize>]) -> Vec<usize> {
    let count = shows.len();
    let mut placed = vec![false; count];
    let mut order = Vec::with_capacity(count);
    while order.len() < count {
        let ready = (0..count)
            .find(|&ch| !placed[ch] && shows[ch].iter().all(|&shown| placed[shown] || shown == ch));
        let next = ready.unwrap_or_else(|| {
            // Every channel left shows one left: follow them from the first
            // until one comes round again, which is on a loop.
            let mut seen = vec![false; count];
            let mut ch = (0..count).find(|&ch| !placed[ch]).unwrap_or(0);
            while !seen[ch] {
                seen[ch] = true;
                ch = shows[ch]
                    .iter()
                    .copied()
                    .filter(|&shown| !placed[shown])
                    .min()
                    .unwrap_or(ch);
            }
            ch
        });
        placed[next] = true;
        order.push(next);
    }
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_render_after_the_ones_they_show() {
        assert_eq!(render_order(&[vec![], vec![]]), vec![0, 1], "as they stand");
        assert_eq!(render_order(&[vec![1], vec![]]), vec![1, 0]);
        assert_eq!(render_order(&[vec![2], vec![0], vec![]]), vec![2, 0, 1]);
        assert_eq!(
            render_order(&[vec![0], vec![]]),
            vec![0, 1],
            "showing itself"
        );
        // Round a loop the first channel found on it goes first...
        assert_eq!(render_order(&[vec![1], vec![0], vec![0]]), vec![0, 1, 2]);
        // ...not one merely showing a channel on it.
        assert_eq!(render_order(&[vec![1], vec![2], vec![1]]), vec![1, 0, 2]);
    }

    // ── CrossfadeEasing tests ────────────────────────────────────────

    #[test]
    fn easing_linear() {
        assert!((CrossfadeEasing::Linear.apply(0.0) - 0.0).abs() < 1e-5);
        assert!((CrossfadeEasing::Linear.apply(0.5) - 0.5).abs() < 1e-5);
        assert!((CrossfadeEasing::Linear.apply(1.0) - 1.0).abs() < 1e-5);
    }

    #[test]
    fn easing_ease_in_out() {
        let e = CrossfadeEasing::EaseInOut;
        assert!((e.apply(0.0) - 0.0).abs() < 1e-5);
        assert!((e.apply(1.0) - 1.0).abs() < 1e-5);
        // Midpoint of smoothstep = 0.5
        assert!((e.apply(0.5) - 0.5).abs() < 1e-5);
        // Should be slow at start (below linear)
        assert!(e.apply(0.25) < 0.25);
    }

    #[test]
    fn easing_ease_in() {
        let e = CrossfadeEasing::EaseIn;
        assert!((e.apply(0.0) - 0.0).abs() < 1e-5);
        assert!((e.apply(1.0) - 1.0).abs() < 1e-5);
        // Ease-in is t² → slower at start
        assert!(e.apply(0.5) < 0.5);
        assert!((e.apply(0.5) - 0.25).abs() < 1e-5);
    }

    #[test]
    fn easing_ease_out() {
        let e = CrossfadeEasing::EaseOut;
        assert!((e.apply(0.0) - 0.0).abs() < 1e-5);
        assert!((e.apply(1.0) - 1.0).abs() < 1e-5);
        // Ease-out: 1-(1-t)² → faster at start
        assert!(e.apply(0.5) > 0.5);
    }

    #[test]
    fn easing_clamps_input() {
        assert!((CrossfadeEasing::Linear.apply(-0.5) - 0.0).abs() < 1e-5);
        assert!((CrossfadeEasing::Linear.apply(1.5) - 1.0).abs() < 1e-5);
    }

    // ── AutoCrossfade tests ──────────────────────────────────────────

    #[test]
    fn auto_crossfade_new() {
        let ac = AutoCrossfade::new(0.0, 1.0, 2.0, CrossfadeEasing::Linear);
        assert_eq!(ac.from, 0.0);
        assert_eq!(ac.to, 1.0);
        assert_eq!(ac.duration, 2.0);
        assert_eq!(ac.elapsed, 0.0);
    }

    #[test]
    fn auto_crossfade_tick_returns_value() {
        let mut ac = AutoCrossfade::new(0.0, 1.0, 2.0, CrossfadeEasing::Linear);
        let val = ac.tick(0.5);
        assert!(val.is_some());
        let v = val.unwrap();
        assert!((v - 0.25).abs() < 1e-5); // 25% through linear
    }

    #[test]
    fn auto_crossfade_tick_completes() {
        let mut ac = AutoCrossfade::new(0.0, 1.0, 1.0, CrossfadeEasing::Linear);
        let val = ac.tick(1.5); // Past duration
        assert!(val.is_none()); // Complete
    }

    #[test]
    fn auto_crossfade_tick_exact_duration() {
        let mut ac = AutoCrossfade::new(0.0, 1.0, 1.0, CrossfadeEasing::Linear);
        let val = ac.tick(1.0);
        assert!(val.is_none()); // Complete at exact duration
    }

    #[test]
    fn auto_crossfade_reverse() {
        let mut ac = AutoCrossfade::new(1.0, 0.0, 2.0, CrossfadeEasing::Linear);
        let val = ac.tick(1.0).unwrap();
        assert!((val - 0.5).abs() < 1e-5); // Halfway back
    }

    #[test]
    fn auto_crossfade_progress() {
        let mut ac = AutoCrossfade::new(0.0, 1.0, 4.0, CrossfadeEasing::Linear);
        assert!((ac.progress() - 0.0).abs() < 1e-5);
        ac.tick(2.0);
        assert!((ac.progress() - 0.5).abs() < 1e-5);
        ac.tick(2.0);
        assert!((ac.progress() - 1.0).abs() < 1e-5);
    }

    #[test]
    fn auto_crossfade_with_easing() {
        let mut ac = AutoCrossfade::new(0.0, 1.0, 2.0, CrossfadeEasing::EaseInOut);
        let val = ac.tick(1.0).unwrap(); // 50% through with ease-in-out
                                         // Smoothstep at 0.5 = 0.5
        assert!((val - 0.5).abs() < 1e-5);
    }

    // ── SequencerState tests ─────────────────────────────────────────

    #[test]
    fn sequencer_state_new() {
        let state = SequencerState::new();
        assert!(!state.playing);
        assert_eq!(state.current_step, 0);
        assert_eq!(state.step_elapsed, 0.0);
    }

    #[test]
    fn sequencer_state_reset() {
        let mut state = SequencerState::new();
        state.playing = true;
        state.current_step = 5;
        state.step_elapsed = 2.5;
        state.reset();
        assert!(!state.playing);
        assert_eq!(state.current_step, 0);
        assert_eq!(state.step_elapsed, 0.0);
    }

    // ── TransitionSequence tests ─────────────────────────────────────

    #[test]
    fn transition_sequence_new() {
        let seq = TransitionSequence::new("Test".into());
        assert_eq!(seq.name, "Test");
        assert!(seq.enabled);
        assert!(seq.steps.is_empty());
        assert!(!seq.state.playing);
    }

    // ── channel_name tests ───────────────────────────────────────────

    #[test]
    fn channel_name_format() {
        assert_eq!(channel_name(0), "Ch 0");
        assert_eq!(channel_name(1), "Ch 1");
        assert_eq!(channel_name(42), "Ch 42");
    }

    /// The name a channel is made with is told from one it was given.
    #[test]
    fn a_made_name_is_told_from_a_given_one() {
        for made in [channel_name(0), channel_name(25)] {
            assert!(is_default_channel_name(&made), "{made}");
        }
        for given in [
            "Ch A",
            "Ch ",
            "Ch 2a",
            "Ch 25 talk",
            "Camera",
            "1_Forward",
            "",
        ] {
            assert!(!is_default_channel_name(given), "{given:?}");
        }
    }

    // ── Mixer-level DnD data model tests ─────────────────────────────
    //
    // Tests for cross-channel deck moves and master effect reordering,
    // matching the logic in apply_deck_and_effect_actions.

    use crate::renderer::GpuContext;

    fn headless_gpu() -> GpuContext {
        GpuContext::new_headless().expect("headless GPU required for tests")
    }

    #[test]
    fn mixer_new_has_two_channels() {
        let gpu = headless_gpu();
        let mixer = Mixer::new(&gpu, 64, 64).unwrap();
        assert_eq!(mixer.channel_count(), 2);
    }

    /// A test's mixer draws no deck less often for being slow (see
    /// `slow_layers_less_often_by_default`).
    #[test]
    fn a_tests_mixer_does_not_draw_slow_decks_less_often() {
        let gpu = headless_gpu();
        let mixer = Mixer::new(&gpu, 64, 64).unwrap();
        assert!(!mixer.slow_layers_less_often);
    }

    #[test]
    fn mixer_add_channel() {
        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        let idx = mixer.add_channel(&gpu, 64, 64).unwrap();
        assert_eq!(idx, 2);
        assert_eq!(mixer.channel_count(), 3);
    }

    #[test]
    fn mixer_move_deck_between_channels() {
        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();

        // Add a solid color deck to channel 0
        let deck = crate::deck::Deck::new_solid_color(&gpu, [1.0, 0.0, 0.0, 1.0], 64, 64).unwrap();
        mixer.channel_mut(0).unwrap().add_deck(deck);
        mixer.channel_mut(0).unwrap().decks[0].opacity = 0.33;

        assert_eq!(mixer.channel(0).unwrap().deck_count(), 1);
        assert_eq!(mixer.channel(1).unwrap().deck_count(), 0);

        // Move deck from ch0 to ch1 (mirrors apply_deck_and_effect_actions logic)
        let slot = mixer.channels_mut()[0].remove_deck_slot(0).unwrap();
        let new_idx = mixer.channels_mut()[1].add_deck_slot(slot);

        assert_eq!(new_idx, 0);
        assert_eq!(mixer.channel(0).unwrap().deck_count(), 0);
        assert_eq!(mixer.channel(1).unwrap().deck_count(), 1);
        assert!((mixer.channel(1).unwrap().decks[0].opacity - 0.33).abs() < 1e-5);
    }

    #[test]
    fn mixer_master_effect_reorder() {
        // Master effects are Vec<Effect> — test the vec reorder pattern
        // used in apply_deck_and_effect_actions
        let mut effects = vec!["master_blur", "master_color", "master_feedback"];
        // Move last to first (from=2, to=0)
        let e = effects.remove(2);
        effects.insert(0, e);
        assert_eq!(
            effects,
            vec!["master_feedback", "master_blur", "master_color"]
        );
    }

    // ── Chaos Tests Round 2: Crossfader/opacity arithmetic ──────────────

    #[test]
    fn chaos_crossfader_opacity_arithmetic_oob() {
        // Simulate the opacity calculation from composite_sub_mix
        let crossfader = 1.5_f32;
        let opacities = [0.8_f32, 0.9];
        let op_a = (1.0 - crossfader) * opacities[0]; // -0.5 * 0.8 = -0.4
        let op_b = crossfader * opacities[1]; // 1.5 * 0.9 = 1.35
        assert!(op_a.is_finite() && op_b.is_finite());
    }

    #[test]
    fn chaos_crossfader_nan_arithmetic() {
        let crossfader = f32::NAN;
        let opacity = 0.8_f32;
        let result = (1.0 - crossfader) * opacity;
        // NaN propagates — document this behavior
        assert!(result.is_nan(), "NaN crossfader should propagate NaN");
    }

    #[test]
    fn chaos_crossfader_infinity_arithmetic() {
        let crossfader = f32::INFINITY;
        let opacity = 0.8_f32;
        let result = (1.0 - crossfader) * opacity;
        assert!(result.is_infinite(), "Inf crossfader produces Inf opacity");
    }

    #[test]
    fn chaos_opacity_nan_does_not_panic() {
        let opacity = f32::NAN;
        let crossfader = 0.5_f32;
        let result = crossfader * opacity;
        assert!(result.is_nan());
    }

    // ── Channel preview / cue tests (issue #72) ──────────────────────

    fn add_solid_deck_to(mixer: &mut Mixer, gpu: &GpuContext, ch_idx: usize, color: [f32; 4]) {
        let deck = crate::deck::Deck::new_solid_color(gpu, color, 64, 64).expect("solid deck");
        mixer
            .channel_mut(ch_idx)
            .expect("channel exists")
            .add_deck(deck);
    }

    fn render_once(mixer: &mut Mixer, gpu: &GpuContext, preview: &[usize]) {
        let audio = crate::audio::AudioData::default();
        let audio_values = crate::modulation::AudioValues::default();
        let analyzer_values = crate::modulation::AnalyzerValues::default();
        let inputs = FrameInputs {
            audio_data: &audio,
            audio_values: &audio_values,
            analyzer_values: &analyzer_values,
            beat_time: None,
            transport: None,
            free_run_time: None,
        };
        mixer
            .render(gpu, &inputs, 60, preview)
            .expect("mixer render");
    }

    #[test]
    fn culled_channel_not_rendered_with_empty_preview() {
        // crossfader defaults to 0.0 → Ch 1 effective opacity is 0 → culled.
        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        add_solid_deck_to(&mut mixer, &gpu, 1, [1.0, 0.0, 0.0, 1.0]);

        render_once(&mut mixer, &gpu, &[]);

        assert_eq!(
            mixer.channel(1).unwrap().active_deck_count,
            0,
            "off-air channel must be culled when not cued"
        );
    }

    #[test]
    fn cued_channel_force_rendered_at_zero_opacity() {
        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        add_solid_deck_to(&mut mixer, &gpu, 1, [1.0, 0.0, 0.0, 1.0]);

        // Same effective-0 state, but Ch 1 is cued → force-rendered.
        render_once(&mut mixer, &gpu, &[1]);

        assert_eq!(
            mixer.channel(1).unwrap().active_deck_count,
            1,
            "cued off-air channel must be force-rendered"
        );
    }

    /// A channel shown in another (a tap) is drawn every frame while that
    /// one is on air (or shown in one that is, down the chain); while all
    /// that show it are off air it is drawn as a tile, as any off-air
    /// channel is — not every frame for an input nobody sees.
    #[test]
    fn a_channel_shown_only_in_off_air_ones_is_drawn_as_a_tile() {
        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        // Ch 1 a picture; Ch 2 shows Ch 1; Ch 3 shows Ch 2. All off air.
        add_solid_deck_to(&mut mixer, &gpu, 1, [1.0, 0.0, 0.0, 1.0]);
        let shows = |mixer: &mut Mixer, at: usize, of: usize| {
            let uuid = mixer.channel(of).unwrap().uuid().to_string();
            let tap = crate::deck::Deck::new_from_tap(
                &gpu,
                crate::deck::TapSource::Channel(uuid),
                "tap",
                64,
                64,
            )
            .expect("tap deck");
            mixer.channel_mut(at).unwrap().add_deck(tap);
        };
        let ch2 = mixer.add_channel(&gpu, 64, 64).unwrap();
        let ch3 = mixer.add_channel(&gpu, 64, 64).unwrap();
        shows(&mut mixer, ch2, 1);
        shows(&mut mixer, ch3, ch2);
        for ch in [1, ch2, ch3] {
            mixer.channel_mut(ch).unwrap().opacity = 0.0;
        }
        mixer.tile_previews = true;
        mixer.tile_channels = vec![1, ch2, ch3];
        let every = tile_every(60);
        let drawn = |mixer: &mut Mixer, frames: u32| {
            let before = mixer.channel(1).unwrap().frames_drawn();
            for _ in 0..frames {
                mixer.prepare_taps(&gpu);
                render_once(mixer, &gpu, &[]);
            }
            mixer.channel(1).unwrap().frames_drawn() - before
        };
        // (Its first picture drawn as soon as one is wanted.)
        drawn(&mut mixer, every);
        assert_eq!(
            drawn(&mut mixer, every * 4),
            4,
            "shown only in off-air inputs: drawn as a tile"
        );
        // Ch 3 on air: it shows Ch 2, which shows Ch 1 — every frame.
        mixer.channel_mut(ch3).unwrap().opacity = 1.0;
        assert_eq!(
            drawn(&mut mixer, every * 4),
            every * 4,
            "shown down the chain from an input on air: every frame"
        );
    }

    /// Layers of one bus are one layer to a Merge between two inputs; a
    /// layer of another bus, of a channel — whatever its UUID — or of the
    /// master is another. And the buses some layer shows are told each
    /// once.
    #[test]
    fn layers_of_one_bus_are_one_to_merge_and_a_bus_is_told_once() {
        use crate::deck::TapSource;
        let gpu = headless_gpu();
        let of = |source: TapSource| crate::deck::Deck::new_from_tap(&gpu, source, "tap", 64, 64).expect("tap deck");
        let key = |source: TapSource| main_transition::merge_key(&of(source)).expect("a layer that matches");
        let bus = || TapSource::Bus("b1".to_string());
        assert_eq!(key(bus()), key(bus()));
        assert_ne!(key(bus()), key(TapSource::Bus("b2".to_string())));
        assert_ne!(key(bus()), key(TapSource::Channel("b1".to_string())));
        assert_ne!(key(bus()), key(TapSource::Channel("bus:b1".to_string())));
        assert_ne!(key(bus()), key(TapSource::MasterProgram));

        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        assert!(mixer.tapped_buses().is_empty());
        let other = mixer.add_channel(&gpu, 64, 64).unwrap();
        mixer.channel_mut(1).unwrap().add_deck(of(bus()));
        mixer.channel_mut(other).unwrap().add_deck(of(bus()));
        mixer.channel_mut(other).unwrap().add_deck(of(TapSource::Bus("b2".to_string())));
        mixer.channel_mut(other).unwrap().add_deck(of(TapSource::MasterProgram));
        assert_eq!(mixer.tapped_buses(), vec!["b1".to_string(), "b2".to_string()]);
    }

    /// A channel that really has the UUID a bus is written under in a show's
    /// file (`bus:` and the bus's — none Nida makes; a file put together by
    /// hand may) is the channel a layer written so shows, as the Nida
    /// before this has it: read as the bus's, the layer is the channel's at
    /// the next frame. With no such channel it is the bus's.
    #[test]
    fn a_channel_named_as_a_bus_is_written_is_the_channel_meant() {
        use crate::deck::TapSource;
        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        let other = mixer.add_channel(&gpu, 64, 64).unwrap();
        let of = |source: TapSource| crate::deck::Deck::new_from_tap(&gpu, source, "tap", 64, 64).expect("tap deck");
        mixer.channel_mut(1).unwrap().add_deck(of(TapSource::Bus("b1".to_string())));
        mixer.channel_mut(1).unwrap().add_deck(of(TapSource::Bus("b2".to_string())));
        let sources = |mixer: &Mixer| -> Vec<TapSource> {
            mixer.channel(1).unwrap().decks.iter().filter_map(|slot| slot.deck.tap.as_ref().map(|tap| tap.source.clone())).collect()
        };
        mixer.prepare_taps(&gpu);
        assert_eq!(sources(&mixer), [TapSource::Bus("b1".to_string()), TapSource::Bus("b2".to_string())]);
        assert_eq!(mixer.channel_named_as_bus("b1"), None);

        mixer.channel_mut(other).unwrap().set_uuid("bus:b1".to_string());
        assert_eq!(mixer.channel_named_as_bus("b1"), Some("bus:b1".to_string()));
        assert_eq!(mixer.channel_named_as_bus("b2"), None);
        assert_eq!(mixer.channel_named_as_bus("bus:b1"), None);
        mixer.prepare_taps(&gpu);
        assert_eq!(
            sources(&mixer),
            [TapSource::Channel("bus:b1".to_string()), TapSource::Bus("b2".to_string())],
            "the channel's layer; the other the bus's still"
        );
        assert_eq!(mixer.tapped_buses(), vec!["b2".to_string()]);
    }

    /// A channel showing itself (a feedback loop), off air: drawn every
    /// frame still, its two pictures swapping each frame — not as a tile,
    /// which would show the two by turns.
    #[test]
    fn a_feedback_loop_off_air_is_drawn_every_frame() {
        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        let ch = mixer.add_channel(&gpu, 64, 64).unwrap();
        let uuid = mixer.channel(ch).unwrap().uuid().to_string();
        let tap = crate::deck::Deck::new_from_tap(
            &gpu,
            crate::deck::TapSource::Channel(uuid),
            "itself",
            64,
            64,
        )
        .expect("tap deck");
        mixer.channel_mut(ch).unwrap().add_deck(tap);
        mixer.channel_mut(ch).unwrap().opacity = 0.0;
        mixer.tile_previews = true;
        mixer.tile_channels = vec![ch];
        let frames = tile_every(60) * 4;
        for _ in 0..frames {
            mixer.prepare_taps(&gpu);
            render_once(&mut mixer, &gpu, &[]);
        }
        assert_eq!(mixer.channel(ch).unwrap().frames_drawn(), frames);
    }

    /// With the control window showing every channel as a tile, an off-air
    /// channel is still drawn — a few times a second — so its tile does not
    /// freeze (a clock stood still until its channel was selected).
    #[test]
    fn an_off_air_channel_is_drawn_now_and_then_for_its_tile() {
        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        add_solid_deck_to(&mut mixer, &gpu, 1, [1.0, 0.0, 0.0, 1.0]);
        let every = tile_every(60);
        for _ in 0..every * 4 {
            render_once(&mut mixer, &gpu, &[]);
        }
        assert_eq!(
            mixer.channel(1).unwrap().frames_drawn(),
            0,
            "culled without tiles"
        );

        // Tiles shown, but not this one (scrolled away): still not drawn.
        mixer.tile_previews = true;
        for _ in 0..every * 4 {
            render_once(&mut mixer, &gpu, &[]);
        }
        assert_eq!(
            mixer.channel(1).unwrap().frames_drawn(),
            0,
            "its tile not seen"
        );
        mixer.tile_channels = vec![1];
        for _ in 0..every * 4 {
            render_once(&mut mixer, &gpu, &[]);
        }
        assert_eq!(
            mixer.channel(1).unwrap().frames_drawn(),
            4,
            "drawn every {every} frames for its tile, not every frame nor never"
        );
    }

    /// Frames drawn with a tile seen: `late_after` says, of each of the
    /// channels (by index) drawn the frame before, whether the frame after
    /// its draw starts late — as the app tells the mixer.
    fn tile_frames(
        mixer: &mut Mixer,
        gpu: &GpuContext,
        frames: u32,
        cued: &[usize],
        late_after: impl Fn(usize) -> bool,
    ) {
        for _ in 0..frames {
            let before: Vec<u32> = mixer.channels.iter().map(Channel::frames_drawn).collect();
            render_once(mixer, gpu, cued);
            mixer.frame_started_late = Some(
                mixer
                    .channels
                    .iter()
                    .enumerate()
                    .any(|(at, ch)| ch.frames_drawn() > before[at] && late_after(at)),
            );
        }
    }

    /// A tile whose draw makes the next frame start late gives way: after
    /// the second such frame it is left a second, then two, four, eight —
    /// its picture on air before its thumbnail (24 generators off air read
    /// fifty late frames in every five seconds on a show Mac). The tile
    /// beside it, light to draw, is drawn at its rate all the while.
    #[test]
    fn a_tile_whose_draw_makes_frames_late_gives_way() {
        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        add_solid_deck_to(&mut mixer, &gpu, 0, [0.0, 0.0, 1.0, 1.0]);
        add_solid_deck_to(&mut mixer, &gpu, 1, [1.0, 0.0, 0.0, 1.0]);
        let light = mixer.add_channel(&gpu, 64, 64).unwrap();
        add_solid_deck_to(&mut mixer, &gpu, light, [0.0, 1.0, 0.0, 1.0]);
        mixer.set_mix_mode(MixMode::Program);
        let on_main = mixer.channel(0).unwrap().uuid().to_string();
        mixer.main_mut().take(MainSource::Channel(on_main), false);
        mixer.tile_previews = true;
        mixer.tile_channels = vec![1, light];
        let every = tile_every(60);
        // Sixteen seconds; every draw of channel 1 makes the next frame late.
        let mut drawn = Vec::new();
        for _ in 0..16 {
            let before = mixer.channel(1).unwrap().frames_drawn();
            tile_frames(&mut mixer, &gpu, 60, &[], |ch| ch == 1);
            drawn.push(mixer.channel(1).unwrap().frames_drawn() - before);
        }
        // Two draws before it is laid to it; then one after a second, one
        // after two more, one after four more, one after eight more.
        assert_eq!(drawn[0], 2, "the first second: {drawn:?}");
        assert_eq!(drawn.iter().sum::<u32>(), 6, "sixteen seconds: {drawn:?}");
        assert_eq!(
            mixer.channel(light).unwrap().frames_drawn(),
            16 * 60 / every,
            "the light tile beside it: at its rate"
        );
        assert_eq!(mixer.tiles_resting(), vec![1], "said to be resting");
        // Cued — the Preview monitor shows it — it is drawn every frame.
        let before = mixer.channel(1).unwrap().frames_drawn();
        tile_frames(&mut mixer, &gpu, 30, &[1], |_| false);
        assert_eq!(mixer.channel(1).unwrap().frames_drawn() - before, 30, "cued: every frame");
    }

    /// With frames drawn ahead a frame waits for the work of the one two
    /// back: it is that frame's tile a late start is laid to. The heavy
    /// tile gives way; the light one drawn in the frame between — the one
    /// before the late frame — is drawn at its rate.
    #[test]
    fn a_late_start_is_laid_to_the_frame_it_waited_for() {
        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        add_solid_deck_to(&mut mixer, &gpu, 0, [0.0, 0.0, 1.0, 1.0]);
        add_solid_deck_to(&mut mixer, &gpu, 1, [1.0, 0.0, 0.0, 1.0]);
        // The heavy one's turn is the frame BEFORE the light one's.
        let heavy = mixer.add_channel(&gpu, 64, 64).unwrap();
        add_solid_deck_to(&mut mixer, &gpu, heavy, [0.0, 1.0, 0.0, 1.0]);
        let light = 1;
        mixer.set_mix_mode(MixMode::Program);
        let on_main = mixer.channel(0).unwrap().uuid().to_string();
        mixer.main_mut().take(MainSource::Channel(on_main), false);
        mixer.tile_previews = true;
        mixer.tile_channels = vec![light, heavy];
        mixer.frames_in_flight = 2;
        let every = tile_every(60);
        // Eight seconds: the frame two after each draw of the heavy one
        // starts late — the one after the light one's draw.
        let mut drew = std::collections::VecDeque::from([false, false]);
        for _ in 0..8 * 60 {
            mixer.frame_started_late = Some(drew.pop_front().unwrap_or(false));
            let before = mixer.channel(heavy).unwrap().frames_drawn();
            render_once(&mut mixer, &gpu, &[]);
            drew.push_back(mixer.channel(heavy).unwrap().frames_drawn() > before);
        }
        assert_eq!(
            mixer.channel(light).unwrap().frames_drawn(),
            8 * 60 / every,
            "the light tile, drawn the frame before each late one: at its rate"
        );
        let heavy_drawn = mixer.channel(heavy).unwrap().frames_drawn();
        assert!((4..=6).contains(&heavy_drawn), "the heavy tile: {heavy_drawn} draws");
        assert_eq!(mixer.tiles_resting(), vec![heavy]);
    }

    /// A show with one input on Main and a second off air, its tile seen,
    /// drawing frames at `fps` with `in_flight` frames in flight: each
    /// frame told whether it started late by `late(frame, draws)` — `draws`
    /// the frames the second input was drawn in so far — or nothing
    /// (`None`), and cued (its Preview) where `cued(frame)`. The frames it
    /// was drawn in.
    fn tile_draws(
        frames: u32,
        fps: u32,
        in_flight: u32,
        late: impl Fn(u32, &[u32]) -> Option<bool>,
        cued: impl Fn(u32) -> bool,
        then: impl FnOnce(&Mixer),
    ) -> Vec<u32> {
        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        add_solid_deck_to(&mut mixer, &gpu, 0, [0.0, 0.0, 1.0, 1.0]);
        add_solid_deck_to(&mut mixer, &gpu, 1, [1.0, 0.0, 0.0, 1.0]);
        mixer.set_mix_mode(MixMode::Program);
        let on_main = mixer.channel(0).unwrap().uuid().to_string();
        mixer.main_mut().take(MainSource::Channel(on_main), false);
        mixer.tile_previews = true;
        mixer.tile_channels = vec![1];
        let audio = crate::audio::AudioData::default();
        let audio_values = crate::modulation::AudioValues::default();
        let analyzer_values = crate::modulation::AnalyzerValues::default();
        let mut draws = Vec::new();
        for frame in 0..frames {
            mixer.frames_in_flight = in_flight;
            mixer.frame_started_late = late(frame, &draws);
            let before = mixer.channel(1).unwrap().frames_drawn();
            let inputs = FrameInputs {
                audio_data: &audio,
                audio_values: &audio_values,
                analyzer_values: &analyzer_values,
                beat_time: None,
                transport: None,
                free_run_time: None,
            };
            let preview: &[usize] = if cued(frame) { &[1] } else { &[] };
            mixer.render(&gpu, &inputs, fps, preview).expect("mixer render");
            if mixer.channel(1).unwrap().frames_drawn() > before {
                draws.push(frame);
            }
        }
        then(&mixer);
        draws
    }

    /// A rest is not taken away by what is said of a draw made before it
    /// began. At 24 frames a second a tile's turn is every other frame, and
    /// with three frames in flight each draw is spoken of three frames on:
    /// the third draw is still on its way when the first two have earned
    /// the rest — and comes back "on time". The tile rests its second all
    /// the same.
    #[test]
    fn a_rest_is_not_taken_away_by_what_is_said_of_a_draw_made_before_it() {
        // Late: the frames three after the first two draws; the third's, on time.
        let late = |frame: u32, draws: &[u32]| {
            Some(draws.iter().take(2).any(|drawn| drawn + 3 == frame))
        };
        // (Its second of rest, begun at the sixth frame, ends at the thirtieth.)
        let draws = tile_draws(29, 24, 3, late, |_| false, |mixer| {
            assert_eq!(mixer.tiles_resting(), vec![1], "resting still");
        });
        assert_eq!(draws, [1, 3, 5], "two draws that earn the rest, one on its way, no more");
    }

    /// A frame after a pause says nothing of the tile drawn before it —
    /// neither that its draw was too much, nor that it was not: what was
    /// noted against the tile stands, and the next late frame after one of
    /// its draws leaves it resting.
    #[test]
    fn a_frame_after_a_pause_says_nothing_of_the_tile_before_it() {
        // The first draw: late. The second: a pause after it. The third: late.
        let late = |frame: u32, draws: &[u32]| match draws.iter().position(|d| d + 1 == frame) {
            Some(1) => None,
            Some(_) => Some(true),
            None => Some(false),
        };
        let draws = tile_draws(60, 60, 1, late, |_| false, |mixer| {
            assert_eq!(mixer.tiles_resting(), vec![1]);
        });
        assert_eq!(draws, [5, 11, 17], "noted, nothing said, then left: {draws:?}");
        // Said to be on time instead, the second draw clears the note: the
        // late frame after the third is a first again, and the tile goes on.
        let late = |frame: u32, draws: &[u32]| {
            Some(draws.iter().position(|d| d + 1 == frame).is_some_and(|at| at == 0 || at == 2))
        };
        let draws = tile_draws(30, 60, 1, late, |_| false, |_| ());
        assert_eq!(draws, [5, 11, 17, 23, 29], "on time between: {draws:?}");
    }

    /// A show with no rate has no late frames: what was held against a tile
    /// is let go when the rate is taken off, and the tile is drawn on its
    /// turns again.
    #[test]
    fn a_show_with_no_rate_holds_nothing_against_a_tile() {
        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        add_solid_deck_to(&mut mixer, &gpu, 0, [0.0, 0.0, 1.0, 1.0]);
        add_solid_deck_to(&mut mixer, &gpu, 1, [1.0, 0.0, 0.0, 1.0]);
        mixer.set_mix_mode(MixMode::Program);
        let on_main = mixer.channel(0).unwrap().uuid().to_string();
        mixer.main_mut().take(MainSource::Channel(on_main), false);
        mixer.tile_previews = true;
        mixer.tile_channels = vec![1];
        tile_frames(&mut mixer, &gpu, 3 * 60, &[], |ch| ch == 1);
        assert_eq!(mixer.tiles_resting(), vec![1], "resting, at 60");
        let audio = crate::audio::AudioData::default();
        let audio_values = crate::modulation::AudioValues::default();
        let analyzer_values = crate::modulation::AnalyzerValues::default();
        let before = mixer.channel(1).unwrap().frames_drawn();
        for _ in 0..12 {
            let inputs = FrameInputs {
                audio_data: &audio,
                audio_values: &audio_values,
                analyzer_values: &analyzer_values,
                beat_time: None,
                transport: None,
                free_run_time: None,
            };
            mixer.render(&gpu, &inputs, 0, &[]).expect("mixer render");
        }
        assert!(mixer.tiles_resting().is_empty(), "no rate: nothing held");
        assert_eq!(
            mixer.channel(1).unwrap().frames_drawn() - before,
            12 / tile_every(0),
            "drawn on its turns"
        );
    }

    /// Cued for a frame — its Preview — an input has nothing held against
    /// its tile, nor laid to a draw of it still to be spoken of: with three
    /// frames in flight, the late start that speaks of the draw before the
    /// cue comes after it, and is not the tile's any more. So the late
    /// start after its next draw is a first, and it is drawn on the turn
    /// after that; not cued, that one was the second, and it rests.
    #[test]
    fn a_draw_still_to_be_spoken_of_is_not_laid_to_an_input_cued_since() {
        // Every draw of its tile is followed, three frames on, by a late one.
        let late = |frame: u32, draws: &[u32]| Some(draws.iter().any(|d| d + 3 == frame));
        // Its tile's turns are frames 5, 11, 17; cued in frame 6 alone.
        let draws = tile_draws(18, 60, 3, late, |frame| frame == 6, |_| ());
        assert_eq!(draws, [5, 6, 11, 17], "cued after its first draw: {draws:?}");
        let draws = tile_draws(18, 60, 3, late, |_| false, |mixer| {
            assert_eq!(mixer.tiles_resting(), vec![1]);
        });
        assert_eq!(draws, [5, 11], "not cued: left after two");
    }

    /// When the frames in flight change, the draws not yet spoken of are
    /// let go: counted back by the new number they would be other frames'.
    /// Its tile drawn with three in flight, and one in flight from the next
    /// frame, which starts late: that is not laid to the draw — the late
    /// start after its NEXT draw is a first, and it is drawn on the turn
    /// after that.
    #[test]
    fn a_change_of_frames_in_flight_lets_go_what_was_not_yet_spoken_of() {
        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        add_solid_deck_to(&mut mixer, &gpu, 0, [0.0, 0.0, 1.0, 1.0]);
        add_solid_deck_to(&mut mixer, &gpu, 1, [1.0, 0.0, 0.0, 1.0]);
        mixer.set_mix_mode(MixMode::Program);
        let on_main = mixer.channel(0).unwrap().uuid().to_string();
        mixer.main_mut().take(MainSource::Channel(on_main), false);
        mixer.tile_previews = true;
        mixer.tile_channels = vec![1];
        // Its tile's turns are frames 5, 11, 17.
        for frame in 0..18 {
            mixer.frames_in_flight = if frame <= 5 { 3 } else { 1 };
            mixer.frame_started_late = Some(frame == 6 || frame == 12);
            render_once(&mut mixer, &gpu, &[]);
        }
        assert_eq!(
            mixer.channel(1).unwrap().frames_drawn(),
            3,
            "one late start is laid to it, not two"
        );
        assert!(mixer.tiles_resting().is_empty());
    }

    /// Two inputs whose tiles share a turn — the second and the eighth, at
    /// 60 — are told of one frame. Tried again after their rest one at a
    /// time, the light one is found light and drawn at its rate; the heavy
    /// one goes on resting.
    #[test]
    fn of_two_tiles_that_share_a_turn_the_light_one_is_not_left_for_the_heavy_one() {
        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        add_solid_deck_to(&mut mixer, &gpu, 0, [0.0, 0.0, 1.0, 1.0]);
        let every = tile_every(60) as usize;
        while mixer.channel_count() < 2 + every {
            mixer.add_channel(&gpu, 64, 64).unwrap();
        }
        let (heavy, light) = (1, 1 + every);
        add_solid_deck_to(&mut mixer, &gpu, heavy, [1.0, 0.0, 0.0, 1.0]);
        add_solid_deck_to(&mut mixer, &gpu, light, [0.0, 1.0, 0.0, 1.0]);
        mixer.set_mix_mode(MixMode::Program);
        let on_main = mixer.channel(0).unwrap().uuid().to_string();
        mixer.main_mut().take(MainSource::Channel(on_main), false);
        mixer.tile_previews = true;
        mixer.tile_channels = vec![heavy, light];
        // Four seconds: both rest a second for the heavy one's draws; then
        // each is tried alone.
        tile_frames(&mut mixer, &gpu, 4 * 60, &[], |ch| ch == heavy);
        let before = mixer.channel(light).unwrap().frames_drawn();
        tile_frames(&mut mixer, &gpu, 4 * 60, &[], |ch| ch == heavy);
        let light_drawn = mixer.channel(light).unwrap().frames_drawn() - before;
        assert!(
            light_drawn >= 4 * 60 / tile_every(60) - 2,
            "the light tile in the next four seconds: {light_drawn} draws"
        );
        assert_eq!(mixer.tiles_resting(), vec![heavy], "only the heavy one rests");
    }

    /// An input taken to Main while its tile rests is drawn every frame at
    /// once, and nothing is held against its tile when it comes off again:
    /// what it shows in a tile of its own turn is not laid to the input it
    /// shows, either.
    #[test]
    fn an_input_taken_on_air_has_nothing_held_against_its_tile() {
        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        add_solid_deck_to(&mut mixer, &gpu, 0, [0.0, 0.0, 1.0, 1.0]);
        add_solid_deck_to(&mut mixer, &gpu, 1, [1.0, 0.0, 0.0, 1.0]);
        mixer.set_mix_mode(MixMode::Program);
        let (first, second) = (
            mixer.channel(0).unwrap().uuid().to_string(),
            mixer.channel(1).unwrap().uuid().to_string(),
        );
        mixer.main_mut().take(MainSource::Channel(first.clone()), false);
        mixer.tile_previews = true;
        mixer.tile_channels = vec![1];
        // Three seconds: left a second, then two — till the 198th frame.
        tile_frames(&mut mixer, &gpu, 3 * 60, &[], |ch| ch == 1);
        assert_eq!(mixer.tiles_resting(), vec![1], "resting");
        mixer.main_mut().take(MainSource::Channel(second), false);
        let before = mixer.channel(1).unwrap().frames_drawn();
        tile_frames(&mut mixer, &gpu, 6, &[], |_| false);
        assert_eq!(mixer.channel(1).unwrap().frames_drawn() - before, 6, "on Main: every frame");
        assert!(mixer.tiles_resting().is_empty(), "and no longer said to rest");
        // Off Main again, twelve frames before its rest would have ended:
        // its tile is drawn on its turns at once.
        mixer.main_mut().take(MainSource::Channel(first), false);
        let before = mixer.channel(1).unwrap().frames_drawn();
        tile_frames(&mut mixer, &gpu, 12, &[], |_| false);
        assert_eq!(
            mixer.channel(1).unwrap().frames_drawn() - before,
            12 / tile_every(60),
            "off Main again: its tile at its rate at once"
        );
    }

    /// One late frame after a tile's draw is not laid to it — a show has a
    /// late frame now and then — and a tile that gave way is drawn at its
    /// rate again once its draws no longer make frames late.
    #[test]
    fn a_tile_that_no_longer_makes_frames_late_is_drawn_at_its_rate_again() {
        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        add_solid_deck_to(&mut mixer, &gpu, 0, [0.0, 0.0, 1.0, 1.0]);
        add_solid_deck_to(&mut mixer, &gpu, 1, [1.0, 0.0, 0.0, 1.0]);
        mixer.set_mix_mode(MixMode::Program);
        let on_main = mixer.channel(0).unwrap().uuid().to_string();
        mixer.main_mut().take(MainSource::Channel(on_main), false);
        mixer.tile_previews = true;
        mixer.tile_channels = vec![1];
        let every = tile_every(60);
        let drawn_in = |mixer: &mut Mixer, frames: u32, late: bool| {
            let before = mixer.channel(1).unwrap().frames_drawn();
            tile_frames(mixer, &gpu, frames, &[], |_| late);
            mixer.channel(1).unwrap().frames_drawn() - before
        };
        // One late frame, after its first draw; then all on time.
        assert_eq!(drawn_in(&mut mixer, every, true), 1);
        assert_eq!(drawn_in(&mut mixer, 120, false), 120 / every, "one late frame: nothing");
        assert!(mixer.tiles_resting().is_empty());
        // Heavy for seven seconds — left a second, two, four — then light.
        let heavy = drawn_in(&mut mixer, 7 * 60, true);
        assert!((4..=5).contains(&heavy), "seven heavy seconds: {heavy} draws");
        assert_eq!(mixer.tiles_resting(), vec![1]);
        // The rest it was last given runs out (eight seconds at most);
        // every draw after it is on time: each halves what is held against
        // it, and within a second of draws nothing is.
        drawn_in(&mut mixer, 8 * 60, false);
        assert!(mixer.tiles_resting().is_empty(), "its rest over");
        drawn_in(&mut mixer, 60, false);
        assert_eq!(drawn_in(&mut mixer, 120, false), 120 / every, "at its rate again");
        // Late again once: noted, not laid to it — the slate is clean.
        assert_eq!(drawn_in(&mut mixer, every, true), 1);
        assert_eq!(drawn_in(&mut mixer, 120, false), 120 / every, "once is chance again");
    }

    /// The rule itself: a first late frame noted, a second a second's rest,
    /// then doubled to eight; a frame on time halves it, and at a second it
    /// is forgotten. A rest is over when its frame has come — counted round.
    #[test]
    fn a_tiles_rest_doubles_to_eight_seconds_and_halves_away() {
        let noted = tile_rest_after(None, true, 100, 60).expect("noted");
        assert_eq!((noted.frames, noted.resting(100), noted.resting(101)), (0, false, false));
        assert_eq!(tile_rest_after(Some(noted), false, 106, 60), None, "chance");
        let mut rest = tile_rest_after(Some(noted), true, 106, 60).expect("a second");
        assert_eq!((rest.until, rest.frames), (166, 60));
        assert!(rest.resting(106) && rest.resting(165) && !rest.resting(166));
        for (at, frames) in [(170, 120), (300, 240), (600, 480), (1200, 480)] {
            rest = tile_rest_after(Some(rest), true, at, 60).expect("longer");
            assert_eq!((rest.until, rest.frames), (at + frames, frames));
        }
        for frames in [240, 120, 60] {
            rest = tile_rest_after(Some(rest), false, 2000, 60).expect("halved");
            assert_eq!((rest.frames, rest.resting(2000)), (frames, false));
        }
        assert_eq!(tile_rest_after(Some(rest), false, 2000, 60), None, "forgotten");
        assert_eq!(tile_rest_after(None, false, 2000, 60), None);
        // At 30 frames a second a second is thirty frames; uncapped, as at 60.
        let at_30 = tile_rest_after(Some(noted), true, 0, 30).expect("a second");
        assert_eq!(at_30.frames, 30);
        assert_eq!(tile_rest_after(Some(noted), true, 0, 0).expect("a second").frames, 60);
        // The frame count comes round: a rest set just before it does.
        let round = tile_rest_after(Some(noted), true, u32::MAX - 10, 60).expect("a second");
        assert!(round.resting(u32::MAX) && round.resting(5) && !round.resting(49));
    }

    /// An input only on Main — on no bus, tapped by nothing, its tile not
    /// seen — is drawn every frame, as is the one cued (Preview): the big
    /// monitors never show the tile rate (Max5 saw them stutter on the
    /// 768aada2 kit while the outputs were smooth).
    #[test]
    fn an_input_on_main_and_the_cued_one_are_drawn_every_frame() {
        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        add_solid_deck_to(&mut mixer, &gpu, 0, [1.0, 0.0, 0.0, 1.0]);
        add_solid_deck_to(&mut mixer, &gpu, 1, [0.0, 1.0, 0.0, 1.0]);
        mixer.set_mix_mode(MixMode::Program);
        let on_main = mixer.channel(0).unwrap().uuid().to_string();
        mixer.main_mut().take(MainSource::Channel(on_main), false);
        mixer.tile_previews = true;
        mixer.tile_channels = Vec::new();
        let frames = tile_every(60) * 4;
        for _ in 0..frames {
            // Ch 2 cued: the Preview monitor shows it.
            render_once(&mut mixer, &gpu, &[1]);
        }
        assert_eq!(
            mixer.channel(0).unwrap().frames_drawn(),
            frames,
            "on Main: every frame"
        );
        assert_eq!(
            mixer.channel(1).unwrap().frames_drawn(),
            frames,
            "cued: every frame"
        );
    }

    /// An off-air input whose tile is seen, showing one whose tile is not:
    /// the one shown is drawn on the seen tile's turns too — not frozen.
    #[test]
    fn a_seen_tile_draws_what_it_shows() {
        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        add_solid_deck_to(&mut mixer, &gpu, 1, [1.0, 0.0, 0.0, 1.0]);
        let ch2 = mixer.add_channel(&gpu, 64, 64).unwrap();
        let uuid = mixer.channel(1).unwrap().uuid().to_string();
        let tap = crate::deck::Deck::new_from_tap(
            &gpu,
            crate::deck::TapSource::Channel(uuid),
            "tap",
            64,
            64,
        )
        .expect("tap deck");
        mixer.channel_mut(ch2).unwrap().add_deck(tap);
        for ch in [1, ch2] {
            mixer.channel_mut(ch).unwrap().opacity = 0.0;
        }
        mixer.tile_previews = true;
        // Only Ch 2's tile seen.
        mixer.tile_channels = vec![ch2];
        let every = tile_every(60);
        for _ in 0..every * 4 {
            mixer.prepare_taps(&gpu);
            render_once(&mut mixer, &gpu, &[]);
        }
        assert_eq!(
            mixer.channel(ch2).unwrap().frames_drawn(),
            4,
            "its tile's turns"
        );
        assert_eq!(
            mixer.channel(1).unwrap().frames_drawn(),
            4,
            "what it shows drawn with it"
        );
    }

    /// A late start is laid to the tile whose turn it was, not to what that
    /// tile shows and has drawn with it: the one that shows gives way — and
    /// with it the draws of what it shows; only it is said to rest.
    #[test]
    fn a_late_start_is_laid_to_the_tile_whose_turn_it_was_not_to_what_it_shows() {
        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        add_solid_deck_to(&mut mixer, &gpu, 1, [1.0, 0.0, 0.0, 1.0]);
        let ch2 = mixer.add_channel(&gpu, 64, 64).unwrap();
        let uuid = mixer.channel(1).unwrap().uuid().to_string();
        let tap = crate::deck::Deck::new_from_tap(
            &gpu,
            crate::deck::TapSource::Channel(uuid),
            "tap",
            64,
            64,
        )
        .expect("tap deck");
        mixer.channel_mut(ch2).unwrap().add_deck(tap);
        for ch in [1, ch2] {
            mixer.channel_mut(ch).unwrap().opacity = 0.0;
        }
        mixer.tile_previews = true;
        mixer.tile_channels = vec![ch2];
        let mut late = false;
        for _ in 0..3 * 60 {
            mixer.prepare_taps(&gpu);
            mixer.frame_started_late = Some(late);
            let before = mixer.channel(ch2).unwrap().frames_drawn();
            render_once(&mut mixer, &gpu, &[]);
            late = mixer.channel(ch2).unwrap().frames_drawn() > before;
        }
        assert_eq!(mixer.tiles_resting(), vec![ch2], "the one whose turn it was");
        let drawn = mixer.channel(ch2).unwrap().frames_drawn();
        assert!((3..=4).contains(&drawn), "three seconds: {drawn} draws");
        assert_eq!(
            mixer.channel(1).unwrap().frames_drawn(),
            drawn,
            "what it shows: drawn with it, no more"
        );
    }

    /// A tile is drawn ten times a second whatever the show's rate: every
    /// sixth frame at 60, every third at 30 — not every frame (30 / 20
    /// rounded down to 1 drew a 30 fps show's off-air inputs every frame).
    #[test]
    fn tiles_are_drawn_ten_times_a_second_at_any_rate() {
        assert_eq!(tile_every(60), 6);
        assert_eq!(tile_every(50), 5);
        assert_eq!(tile_every(30), 3);
        assert_eq!(tile_every(25), 3);
        assert_eq!(tile_every(24), 2);
        assert_eq!(tile_every(5), 1);
        assert_eq!(tile_every(0), 6, "uncapped: as at 60");
    }

    #[test]
    fn empty_preview_matches_baseline() {
        // The live channel (Ch 0, effective opacity 1.0) renders regardless of
        // preview, guarding that the preview set only ever adds renders.
        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        add_solid_deck_to(&mut mixer, &gpu, 0, [0.0, 1.0, 0.0, 1.0]);
        add_solid_deck_to(&mut mixer, &gpu, 1, [1.0, 0.0, 0.0, 1.0]);

        render_once(&mut mixer, &gpu, &[]);

        assert_eq!(mixer.channel(0).unwrap().active_deck_count, 1);
        assert_eq!(mixer.channel(1).unwrap().active_deck_count, 0);
    }

    // ── Parameter router: UUID addressing survives reorder (WS2) ─────
    //
    // Regression guard for /spec/parameter-routing.md: modulators are
    // addressed by stable UUID, so removing an earlier source (which shifts
    // positional indices) must not retarget a saved binding.

    #[test]
    fn param_router_addresses_modulator_by_uuid_after_reorder() {
        use crate::modulation::ModulationSource;
        use crate::param_router::{apply_param_by_path, EntityKind, ParamRouteError};

        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();

        // Two LFOs; `b` starts at positional index 1.
        let a = mixer
            .modulation_mut()
            .add_source(ModulationSource::sine_lfo(1.0));
        let b = mixer
            .modulation_mut()
            .add_source(ModulationSource::sine_lfo(1.0));

        // Remove `a` → `b` shifts to positional index 0. Under the old
        // index-based router, `mod/<b>` would have missed or hit the wrong
        // source; under UUID addressing it still resolves to `b`.
        mixer.modulation_mut().remove_source(&a);

        let path = format!("mod/{b}/frequency");
        assert!(apply_param_by_path(&mut mixer, &path, 0.5).is_ok());

        // 0.01 + 0.5 * 9.99 = 5.005 proves `b` was the source mutated.
        let entry = mixer.modulation().find_source_by_uuid(&b).unwrap();
        if let ModulationSource::LFO { frequency, .. } = entry.source {
            assert!((frequency - 5.005).abs() < 1e-4, "frequency = {frequency}");
        } else {
            panic!("expected LFO");
        }

        // Unknown modulator UUID resolves to a structured error, not a silent no-op.
        let err = apply_param_by_path(&mut mixer, "mod/deadbeef/frequency", 0.5).unwrap_err();
        assert!(matches!(
            err,
            ParamRouteError::UnknownEntity {
                kind: EntityKind::Modulator,
                ..
            }
        ));
    }

    // ── Macro controls: one control → many targets via the router ─────

    #[test]
    fn macro_value_fans_out_to_multiple_targets() {
        use crate::macros::{MacroKind, MacroTarget};
        use crate::param_router::{apply_param_by_path, EntityKind, ParamRouteError};

        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        add_solid_deck_to(&mut mixer, &gpu, 0, [1.0, 0.0, 0.0, 1.0]);
        let deck_uuid = mixer.channel(0).unwrap().decks[0].deck.uuid().to_string();

        // One knob → crossfader + deck opacity (inverted).
        let macro_uuid = mixer.macros_mut().add_macro(MacroKind::Knob);
        {
            let m = mixer.macros_mut().find_mut(&macro_uuid).unwrap();
            m.targets.push(MacroTarget::new("crossfader"));
            let mut inv = MacroTarget::new(format!("deck/{deck_uuid}/opacity"));
            inv.invert = true;
            m.targets.push(inv);
        }

        let path = format!("macro/{macro_uuid}/value");
        assert!(apply_param_by_path(&mut mixer, &path, 0.75).is_ok());

        assert!((mixer.crossfader() - 0.75).abs() < 1e-5);
        assert!(
            (mixer.channel(0).unwrap().decks[0].opacity - 0.25).abs() < 1e-5,
            "inverted target should be 1 - 0.75"
        );

        // Unknown macro UUID → structured error, not silent.
        let err = apply_param_by_path(&mut mixer, "macro/deadbeef/value", 0.5).unwrap_err();
        assert!(matches!(
            err,
            ParamRouteError::UnknownEntity {
                kind: EntityKind::Macro,
                ..
            }
        ));
    }

    #[test]
    fn macro_modulation_drives_targets_on_top_of_base() {
        use crate::macros::{Macro, MacroKind, MacroTarget};
        use crate::modulation::{AnalyzerValues, AudioValues, ModulationSource};

        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        add_solid_deck_to(&mut mixer, &gpu, 0, [1.0, 0.0, 0.0, 1.0]);
        let deck_uuid = mixer.channel(0).unwrap().decks[0].deck.uuid().to_string();

        // Knob macro at base 0.5 driving deck opacity.
        let macro_uuid = mixer.macros_mut().add_macro(MacroKind::Knob);
        {
            let m = mixer.macros_mut().find_mut(&macro_uuid).unwrap();
            m.value = 0.5;
            m.targets
                .push(MacroTarget::new(format!("deck/{deck_uuid}/opacity")));
        }

        // Assign an LFO to the macro's value key and advance the engine.
        let src = mixer
            .modulation_mut()
            .add_source(ModulationSource::sine_lfo(1.0));
        let key = Macro::value_mod_key(&macro_uuid);
        mixer.modulation_mut().assign(&key, &src, 1.0, None);
        mixer.update_modulation(
            None,
            None,
            &AudioValues::default(),
            &AnalyzerValues::default(),
        );

        mixer.apply_macro_modulation();

        // The opacity target must equal the modulated (base + offset) value, and
        // the macro's stored base must be untouched.
        let offset = mixer.modulation().get_modulation(&key);
        let expected = (0.5 + offset).clamp(0.0, 1.0);
        assert!(
            (mixer.channel(0).unwrap().decks[0].opacity - expected).abs() < 1e-5,
            "opacity {} should equal modulated effective {expected}",
            mixer.channel(0).unwrap().decks[0].opacity
        );
        assert!(
            (mixer.macros().find(&macro_uuid).unwrap().value - 0.5).abs() < 1e-6,
            "modulation must not overwrite the macro base value"
        );
    }

    #[test]
    fn macro_modulation_noop_without_assignment() {
        use crate::macros::{MacroKind, MacroTarget};
        use crate::modulation::ModulationSource;

        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        add_solid_deck_to(&mut mixer, &gpu, 0, [1.0, 0.0, 0.0, 1.0]);
        let deck_uuid = mixer.channel(0).unwrap().decks[0].deck.uuid().to_string();
        mixer.channels_mut()[0].decks[0].opacity = 0.33;

        let macro_uuid = mixer.macros_mut().add_macro(MacroKind::Knob);
        mixer
            .macros_mut()
            .find_mut(&macro_uuid)
            .unwrap()
            .targets
            .push(MacroTarget::new(format!("deck/{deck_uuid}/opacity")));
        // A source exists but is NOT assigned to the macro → macro is left alone.
        mixer
            .modulation_mut()
            .add_source(ModulationSource::sine_lfo(1.0));

        mixer.apply_macro_modulation();

        assert!(
            (mixer.channel(0).unwrap().decks[0].opacity - 0.33).abs() < 1e-6,
            "unmodulated macro must not touch its targets each frame"
        );
    }

    #[test]
    fn clear_assignment_source_removes_only_that_source() {
        use crate::macros::{Macro, MacroKind};
        use crate::modulation::ModulationSource;

        let gpu = headless_gpu();
        let mut mixer = Mixer::new(&gpu, 64, 64).unwrap();
        let macro_uuid = mixer.macros_mut().add_macro(MacroKind::Knob);
        let key = Macro::value_mod_key(&macro_uuid);

        // Two sources assigned to the same macro value.
        let a = mixer
            .modulation_mut()
            .add_source(ModulationSource::sine_lfo(1.0));
        let b = mixer
            .modulation_mut()
            .add_source(ModulationSource::sine_lfo(2.0));
        mixer.modulation_mut().assign(&key, &a, 1.0, None);
        mixer.modulation_mut().assign(&key, &b, 1.0, None);
        assert!(mixer.modulation().has_modulation(&key));

        // Removing one leaves the other intact.
        mixer.modulation_mut().clear_assignment_source(&key, &a);
        assert!(
            mixer.modulation().has_modulation(&key),
            "the second source must still drive the macro"
        );

        // Removing the last drops the target entirely.
        mixer.modulation_mut().clear_assignment_source(&key, &b);
        assert!(
            !mixer.modulation().has_modulation(&key),
            "removing the last source clears the target"
        );
    }
}
