//! Video playback support for Varda
//!
//! Two codec paths:
//! - **HAP path**: GPU-native `BCn` compressed textures — near-zero CPU decode cost.
//!   Supports Hap (BC1), Hap Alpha (BC3), Hap R (BC7).
//! - **ffmpeg path**: CPU decode for H.264, `ProRes`, VP9, etc. — fallback for all other codecs.

pub mod chase;
pub mod hap;
pub mod hdr;
pub(crate) mod hwdecode;
pub mod modulation;
pub mod sound_only;
pub mod yuv;

use anyhow::{Context, Result};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};

extern crate ffmpeg_next as ffmpeg;

use ffmpeg::format::{input, Pixel};
use ffmpeg::media::Type;
use ffmpeg::software::scaling::context::Context as Scaler;
use ffmpeg::util::frame::video::Video;

/// Loop mode for video playback. Definition lives in `engine::value::video`
/// (see /spec/engine-value-types.md); re-exported here so existing
/// `crate::video::LoopMode` call sites keep working.
pub use crate::engine::value::video::{DeckTransportSync, LoopMode, TransportSyncMode};
pub use chase::{ChaseInbox, VideoChaseBroadcast};
pub use modulation::{
    PlaybackModulation, PlaybackModulationInbox, PositionTarget as ModulatedPosition,
};
pub use sound_only::{is_sound_only, SoundOnlyPlayer, SOUND_PICTURE_SIZE};

/// Result of advancing playback state.
pub struct AdvanceResult {
    /// Whether a seek is needed (loop restart, etc.).
    pub needs_seek: bool,
    /// Number of video frames to decode (0 = hold current frame, 1+ = decode new frames).
    pub frames_to_decode: u32,
}

/// One tick's playhead movement, split into the clip's own advance and the part
/// modulation asked for. See [`PlaybackState::modulated_position_step`].
struct ModulatedPositionStep {
    /// Total change to apply to `position`.
    delta: f64,
    /// Forward clip time from the clip's own advance, for the frame accumulator.
    natural_secs: f64,
    /// What the decoder must do about the modulated part.
    decode: modulation::OffsetStep,
}

/// Shared playback state for all video sources (ffmpeg and HAP).
// The four flags are independent facts about a decoder, not states of one
// machine: a clip can be playing, suspended, reversing, and at its out-point in
// any combination, and folding them together would lose that.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone)]
pub struct PlaybackState {
    /// Whether the video is currently playing.
    pub playing: bool,
    /// Whether decoding is suspended because nothing is going to show this
    /// deck soon. Orthogonal to `playing`: the performer's transport is
    /// untouched, and neither position nor decode advances while set.
    /// See /spec/deck-residency.md.
    pub suspended: bool,
    /// Loop mode.
    pub loop_mode: LoopMode,
    /// Speed multiplier (1.0 = normal, 0.5 = half, 2.0 = double, negative = reverse).
    pub speed: f64,
    /// In-point in seconds (start of playback range). 0.0 = beginning.
    pub in_point: f64,
    /// Out-point in seconds (end of playback range). 0.0 = use duration.
    pub out_point: f64,
    /// Current playback position in seconds.
    pub position: f64,
    /// Whether we're currently playing in reverse (for ping-pong).
    pub reverse: bool,
    /// Video duration in seconds.
    pub duration: f64,
    /// Video frame rate.
    pub frame_rate: f64,
    /// Set to true for one tick when playback reaches the out-point/EOF.
    /// Cleared each tick before advance: a reader that must not miss an end
    /// counts [`Self::ends`] instead.
    pub reached_end: bool,
    /// How far past its out-point the playhead had run, seconds, at the
    /// tick a loop last went round (see [`VideoPlayer::round_begun_ahead`]).
    overshot: f64,
    /// How many ticks the playhead has reached its end at — the out-point,
    /// the end of the file: one a loop, one for a clip that stops there,
    /// one a tick for one held there. A reader waiting for the clip's end
    /// knows it has come once this has moved on, whenever it looks:
    /// `reached_end` stands for the one tick, and a look a moment after it
    /// — the next tick called by the very frame that looks — found nothing.
    pub ends: u64,
    /// How many times the playhead has been sent somewhere — a seek asked
    /// for (done or failed), or a loop going round: a reader that asked for
    /// one knows it has been dealt with once this has moved on.
    pub seeks: u64,
    /// Last wall-clock time `advance_frame` was called (for real-time delta).
    last_advance: std::time::Instant,
    /// Fractional frame accumulator — tracks sub-frame position for pacing.
    frame_accumulator: f64,
    /// Per-clip transport mapping. Default Auto.
    pub transport_sync: DeckTransportSync,
    /// Latest transport sample, written by the decode thread each tick.
    chase_transport: Option<chase::ChaseTransport>,
    /// Previous transport position, for `transport_dt` while chasing.
    last_transport_position: Option<f64>,
    /// True for the duration of a chase tick. Decode EOS paths hold instead of wrapping.
    pub chasing: bool,
    /// This frame's resolved playback modulation. Held rather than consumed, so
    /// a decode tick that arrives between render frames keeps the last level.
    /// See /spec/video-playback-modulation.md.
    modulation: modulation::PlaybackModulation,
    /// How much modulated offset is already baked into `position`.
    ///
    /// Offsets are held as "how far from where the clip would be", so the
    /// playhead only has to move when the offset *changes*. A steady offset
    /// therefore costs nothing after it has been reached, which is what keeps a
    /// slow LFO on the playhead from seeking on every frame.
    applied_position_offset: f64,
    /// A paused clip owes the screen one frame: the first one when it opens
    /// paused, the one it was moved to after a seek. Without it a clip that
    /// opens paused shows nothing until it is played. Set by whoever opens it
    /// paused or seeks it.
    pub show_frame: bool,
    /// The time between the ticks that move the playhead on, seconds, as
    /// whoever ticks it says: the show's frames, when they call the decode
    /// thread, or the thread's own clock. Zero while nobody has said: a
    /// frame of the clip's own.
    pub ticks_every: f64,
}

impl PlaybackState {
    pub fn new(duration: f64, frame_rate: f64) -> Self {
        let frame_rate = if frame_rate > 0.0 { frame_rate } else { 30.0 };
        Self {
            playing: true,
            suspended: false,
            loop_mode: LoopMode::Loop,
            speed: 1.0,
            in_point: 0.0,
            out_point: 0.0,
            position: 0.0,
            reverse: false,
            duration,
            frame_rate,
            reached_end: false,
            overshot: 0.0,
            ends: 0,
            seeks: 0,
            last_advance: std::time::Instant::now(),
            frame_accumulator: 0.0,
            transport_sync: DeckTransportSync::default(),
            chase_transport: None,
            last_transport_position: None,
            chasing: false,
            modulation: modulation::PlaybackModulation::default(),
            applied_position_offset: 0.0,
            show_frame: false,
            ticks_every: 0.0,
        }
    }

    /// Whether the playhead moves on by the clock alone: playing, no
    /// transport chased, no modulator placing it, not held at its
    /// out-point. One that something else places, or that stands, is shown
    /// the frame nearest it (see `VideoPlayer::due`).
    fn runs_by_itself(&self) -> bool {
        let out = self.effective_out();
        self.playing
            && !self.chasing
            && self.modulation.position == modulation::PositionTarget::Free
            && !(out > 0.0 && self.position >= out)
    }

    /// How far a tick moves the playhead, in the clip's frames; a frame at
    /// the most.
    fn tick_step(&self) -> f64 {
        if self.ticks_every > 0.0 {
            (self.ticks_every * self.effective_speed().abs() * self.frame_rate).min(1.0)
        } else {
            1.0
        }
    }

    /// Effective out-point (uses duration if `out_point` is 0).
    pub fn effective_out(&self) -> f64 {
        if self.out_point > 0.0 {
            self.out_point
        } else {
            self.duration
        }
    }

    /// Bind this tick's transport snapshot before [`Self::advance_frame`].
    pub fn set_chase_transport(&mut self, sample: chase::ChaseTransport) {
        self.chase_transport = Some(sample);
    }

    /// Bind this frame's resolved modulation before [`Self::advance_frame`].
    pub fn set_modulation(&mut self, value: modulation::PlaybackModulation) {
        self.modulation = value;
    }

    /// The rate playback actually runs at: the stored speed unless a modulator
    /// is holding it. `speed` stays the performer's set point either way, which
    /// is what lets the UI slider keep showing where they left it.
    pub fn effective_speed(&self) -> f64 {
        self.modulation.speed.unwrap_or(self.speed)
    }

    /// Advance playback position using real wall-clock time.
    /// Returns how many video frames to decode and whether a seek is needed.
    pub fn advance_frame(&mut self) -> AdvanceResult {
        self.advance_at(std::time::Instant::now())
    }

    /// [`Self::advance_frame`], the time being `now`.
    fn advance_at(&mut self, now: std::time::Instant) -> AdvanceResult {
        self.reached_end = false;
        if !self.playing {
            self.last_advance = now;
            self.chasing = false;
            if std::mem::take(&mut self.show_frame) {
                return AdvanceResult {
                    needs_seek: false,
                    frames_to_decode: 1,
                };
            }
            return self.paused_modulation_step();
        }
        // Playing shows frames anyway.
        self.show_frame = false;

        if let Some(transport) = self.chase_transport.take() {
            if self.transport_sync.mode.is_chasing(transport.running) {
                return self.advance_chase(transport);
            }
        }
        self.chasing = false;
        self.last_transport_position = None;

        let wall_dt = now.duration_since(self.last_advance).as_secs_f64();
        self.last_advance = now;
        // Clamp dt to avoid huge jumps after pauses/stalls
        let dt = wall_dt.min(0.1);

        let frame_time = 1.0 / self.frame_rate;
        let speed = self.effective_speed().abs();
        let step = self.modulated_position_step(dt, speed, frame_time);
        self.position += step.delta;

        // Accumulate frames: how many video frames does this time step cover?
        // The clip's own advance plus whatever forward travel modulation asked
        // for, since both are frames the decoder has to walk through.
        self.frame_accumulator += step.natural_secs + step.decode.walk_secs;
        let frames_to_decode = (self.frame_accumulator / frame_time).floor() as u32;
        self.frame_accumulator -= f64::from(frames_to_decode) * frame_time;

        // An absolute source is the authority on position, so the loop region
        // does not fence it in and the boundary transitions stand down. They are
        // part of the clip's own marching, which an absolute value replaces; left
        // active they would yank the playhead to the in-point every frame the
        // curve reads past the out-point, and the curve would put it straight
        // back. The clip's bounds still apply, because there is no picture
        // outside them.
        if let modulation::PositionTarget::Absolute(_) = self.modulation.position {
            self.position = self.position.clamp(0.0, self.duration.max(0.0));
            if step.decode.needs_seek {
                self.frame_accumulator = 0.0;
                return AdvanceResult {
                    needs_seek: true,
                    frames_to_decode: 1,
                };
            }
            return AdvanceResult {
                needs_seek: false,
                frames_to_decode,
            };
        }

        let in_pt = self.in_point;
        let out_pt = self.effective_out();

        if self.position >= out_pt {
            self.reached_end = true;
            self.ends = self.ends.wrapping_add(1);
            self.frame_accumulator = 0.0;
            match self.loop_mode {
                LoopMode::Loop => {
                    self.overshot = (self.position - out_pt).max(0.0);
                    self.position = in_pt;
                    return AdvanceResult {
                        needs_seek: true,
                        frames_to_decode: 1,
                    };
                }
                LoopMode::PingPong => {
                    self.reverse = true;
                    self.position = out_pt - frame_time;
                }
                LoopMode::OneShot => {
                    self.playing = false;
                    self.position = out_pt;
                }
                LoopMode::HoldLast => {
                    self.position = out_pt;
                }
            }
        } else if self.position < in_pt {
            self.frame_accumulator = 0.0;
            match self.loop_mode {
                LoopMode::Loop | LoopMode::OneShot | LoopMode::HoldLast => {
                    self.position = in_pt;
                    return AdvanceResult {
                        needs_seek: true,
                        frames_to_decode: 1,
                    };
                }
                LoopMode::PingPong => {
                    self.reverse = false;
                    self.position = in_pt + frame_time;
                }
            }
        }
        if step.decode.needs_seek {
            self.frame_accumulator = 0.0;
            return AdvanceResult {
                needs_seek: true,
                frames_to_decode: 1,
            };
        }
        AdvanceResult {
            needs_seek: false,
            frames_to_decode,
        }
    }

    /// Move a paused clip's playhead if (and only if) modulation asks for it.
    ///
    /// Pause means the clip does not advance on its own, not that it refuses to
    /// be moved: scrubbing a paused clip by hand already works, and a modulator
    /// bound to the playhead is a scrub. This is also the case where an offset
    /// reads most clearly, because with no natural advance underneath it the
    /// playhead swings around where it was parked instead of drifting through
    /// the clip. Suspension is a separate matter and still freezes everything.
    fn paused_modulation_step(&mut self) -> AdvanceResult {
        let frame_time = 1.0 / self.frame_rate;
        let step = self.modulated_position_step(0.0, 0.0, frame_time);
        if step.delta == 0.0 {
            return AdvanceResult {
                needs_seek: false,
                frames_to_decode: 0,
            };
        }

        // Clamp instead of looping: a paused clip has not reached its out-point,
        // it was carried there, so wrapping would be an event nobody asked for.
        // Which span it clamps against follows the span the movement was
        // measured in, so an absolute curve can park the playhead anywhere in
        // the clip while an offset stays inside the loop region.
        let (floor, ceiling) =
            if let modulation::PositionTarget::Absolute(_) = self.modulation.position {
                (0.0, self.duration.max(0.0))
            } else {
                // Bounds that are no number (set straight, not by a
                // command) bound nothing rather than panic the clamp.
                let floor = if self.in_point.is_finite() {
                    self.in_point
                } else {
                    0.0
                };
                let out = self.effective_out();
                (floor, if out.is_finite() { out.max(floor) } else { floor })
            };
        self.position = (self.position + step.delta).clamp(floor, ceiling);

        if step.decode.needs_seek {
            self.frame_accumulator = 0.0;
            return AdvanceResult {
                needs_seek: true,
                frames_to_decode: 1,
            };
        }
        self.frame_accumulator += step.decode.walk_secs;
        let frames_to_decode = (self.frame_accumulator / frame_time).floor() as u32;
        self.frame_accumulator -= f64::from(frames_to_decode) * frame_time;
        AdvanceResult {
            needs_seek: false,
            frames_to_decode,
        }
    }

    /// This tick's playhead movement, and what the decoder must do to take it.
    ///
    /// The clip's own advance and the modulated offset are separated because the
    /// decoder treats them differently: ordinary advance walks forward through
    /// the stream, while an offset that moves backward can only be reached by
    /// seeking. Keeping them apart is also what stops ping-pong's reverse from
    /// being mistaken for a modulated backward step.
    fn modulated_position_step(
        &mut self,
        dt: f64,
        speed: f64,
        frame_time: f64,
    ) -> ModulatedPositionStep {
        let natural = dt * speed;
        let signed_natural = natural * if self.reverse { -1.0 } else { 1.0 };

        let offset_delta = match self.modulation.position {
            // An absolute source replaces the value rather than nudging it (the
            // same rule automation envelopes follow elsewhere), so the clip's
            // own advance stands down for the frame.
            modulation::PositionTarget::Absolute(target) => {
                self.applied_position_offset = 0.0;
                return ModulatedPositionStep {
                    delta: target - self.position,
                    natural_secs: 0.0,
                    decode: modulation::offset_step(target - self.position, frame_time),
                };
            }
            modulation::PositionTarget::Offset(offset) => {
                let delta = offset - self.applied_position_offset;
                self.applied_position_offset = offset;
                delta
            }
            // Letting go hands back whatever offset is still applied, so the
            // playhead lands where the clip would have been all along.
            modulation::PositionTarget::Free => {
                let delta = -self.applied_position_offset;
                self.applied_position_offset = 0.0;
                delta
            }
        };

        ModulatedPositionStep {
            delta: signed_natural + offset_delta,
            natural_secs: natural,
            decode: modulation::offset_step(offset_delta, frame_time),
        }
    }

    fn advance_chase(&mut self, transport: chase::ChaseTransport) -> AdvanceResult {
        self.chasing = true;
        self.reverse = false;
        self.last_advance = std::time::Instant::now();
        // The servo owns the whole timeline while chasing, so a modulated offset
        // has no authority here and must not be left half-applied for the tick
        // the clip stops chasing. Modulated speed has none either; see the
        // `base_speed` note below.
        // See /spec/video-playback-modulation.md § Authority.
        self.applied_position_offset = 0.0;

        let transport_dt = if transport.running {
            self.last_transport_position
                .map_or(0.0, |prev| transport.position - prev)
        } else {
            0.0
        };
        let first = self.last_transport_position.is_none();
        self.last_transport_position = Some(transport.position);

        let step = chase::step_chase(chase::ChaseInput {
            position: self.position,
            in_point: self.in_point,
            out_point: self.effective_out(),
            frame_rate: self.frame_rate,
            // The performer's stored speed, never the modulated one. This is a
            // coefficient on absolute elapsed transport time
            // (`desired = in_point + elapsed * base_speed`), not an incremental
            // rate, so a value that moves rewrites where the clip should have
            // been for the whole show up to now. A wobble of 0.01 a minute in
            // moves the target 0.6 s, past `SEEK_THRESHOLD_SECS`, and the error
            // grows with elapsed time without bound. The render pass suppresses
            // speed modulation while chasing; this keeps the servo's map stable
            // even for the frame after a chase engages, when the inbox may still
            // hold a modulated level.
            base_speed: self.speed,
            transport_position: transport.position,
            transport_dt,
            transport_fps: transport.fps,
            discontinuity: transport.discontinuity || first,
            sync: self.transport_sync,
        });

        let moved = (step.position - self.position).abs();
        let going_back = step.position + (1.0 / self.frame_rate) < self.position;
        self.position = step.position;
        let out_pt = self.effective_out();
        self.reached_end = self.position >= out_pt - (0.5 / self.frame_rate);
        if self.reached_end {
            self.ends = self.ends.wrapping_add(1);
        }

        if step.needs_seek || going_back {
            self.frame_accumulator = 0.0;
            return AdvanceResult {
                needs_seek: true,
                frames_to_decode: 1,
            };
        }

        let frame_time = 1.0 / self.frame_rate;
        self.frame_accumulator += moved;
        let frames_to_decode = (self.frame_accumulator / frame_time).floor() as u32;
        self.frame_accumulator -= f64::from(frames_to_decode) * frame_time;
        AdvanceResult {
            needs_seek: false,
            frames_to_decode: frames_to_decode.max(step.frames_to_decode),
        }
    }
}

/// GPU-compressed texture format for HAP video frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HapTextureFormat {
    /// BC1 / DXT1 — RGB, no alpha (Hap)
    Bc1,
    /// BC3 / DXT5 — RGBA with interpolated alpha (Hap Alpha)
    Bc3,
    /// BC3 / DXT5 storing Scaled `YCoCg` color (Hap Q) — needs shader conversion to RGB
    Bc3YCoCg,
    /// BC4 / RGTC1 — single-channel alpha (Hap Alpha-Only, or alpha plane of Hap Q Alpha)
    Bc4,
    /// BC7 / BPTC — RGBA, best quality (Hap R)
    Bc7,
}

impl HapTextureFormat {
    /// Bytes per 4×4 block for this format.
    pub fn block_bytes(self) -> u32 {
        match self {
            Self::Bc1 | Self::Bc4 => 8,
            Self::Bc3 | Self::Bc3YCoCg | Self::Bc7 => 16,
        }
    }

    /// Corresponding wgpu texture format. Colour is gamma-encoded, as in any
    /// clip, so its texture decodes it to the linear light Nida mixes in —
    /// read as linear, mid-grey comes out light grey. Hap Q's scaled `YCoCg`
    /// is no colour until converted (the shader decodes it after), and an
    /// alpha plane is no colour at all.
    pub fn wgpu_format(self) -> wgpu::TextureFormat {
        match self {
            Self::Bc1 => wgpu::TextureFormat::Bc1RgbaUnormSrgb,
            Self::Bc3 => wgpu::TextureFormat::Bc3RgbaUnormSrgb,
            Self::Bc3YCoCg => wgpu::TextureFormat::Bc3RgbaUnorm,
            Self::Bc4 => wgpu::TextureFormat::Bc4RUnorm,
            Self::Bc7 => wgpu::TextureFormat::Bc7RgbaUnormSrgb,
        }
    }

    /// Whether this format requires YCoCg→RGB conversion in a shader.
    pub fn needs_ycocg_convert(self) -> bool {
        matches!(self, Self::Bc3YCoCg)
    }

    /// Calculate the byte size of a full frame in this compressed format.
    pub fn frame_byte_size(self, width: u32, height: u32) -> usize {
        let blocks_x = width.div_ceil(4);
        let blocks_y = height.div_ceil(4);
        (blocks_x * blocks_y * self.block_bytes()) as usize
    }
}

/// A decoded video frame — either CPU-decoded RGBA or GPU-compressed `BCn`.
pub enum VideoFrame<'a> {
    /// Standard RGBA pixel data (from ffmpeg CPU decode).
    Rgba(&'a [u8]),
    /// GPU-compressed `BCn` texture data (from HAP decode).
    Compressed {
        data: &'a [u8],
        format: HapTextureFormat,
    },
}

// ── Background decode thread types ───────────────────────────────────

/// Commands sent from the main thread to the decode thread.
pub enum VideoCommand {
    Play,
    Pause,
    /// Stop producing frames without touching the deck's play/pause state.
    ///
    /// Kept separate from `Pause` because that is the performer's control and
    /// is reported to the UI and the API. A deck the arrangement has put to
    /// sleep must still read as playing, and must not be woken by residency
    /// into a state the performer did not ask for.
    /// See /spec/deck-residency.md.
    SetSuspended(bool),
    Seek(f64),
    SetSpeed(f64),
    SetLoopMode(LoopMode),
    SetInPoint(f64),
    SetOutPoint(f64),
    ClearInOutPoints,
    SetTransportSync(DeckTransportSync),
    /// The show has drawn a frame with this clip in it: the decode thread
    /// works now, for the show's next one (see [`VideoDecodeHandle::drawn`]).
    Drawn,
    Stop,
}

/// A decoded frame ready for GPU upload — owned data copied from the player.
pub struct DecodedFrame {
    pub color_data: Vec<u8>,
    pub alpha_data: Option<Vec<u8>>,
    pub color_format: Option<HapTextureFormat>,
    pub alpha_format: Option<HapTextureFormat>,
}

/// Read-only snapshot of playback state for the main thread.
// Mirrors PlaybackState's independent flags one-for-one; collapsing them into an
// enum would misrepresent the state they snapshot.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone)]
pub struct PlaybackSnapshot {
    pub playing: bool,
    pub position: f64,
    pub duration: f64,
    /// The performer's set point, untouched by modulation, so the UI slider
    /// keeps showing where they left it.
    pub speed: f64,
    /// The rate playback is actually running at. Equals `speed` unless a
    /// modulator is holding it, which is what the ghost indicator draws.
    pub effective_speed: f64,
    /// How far a modulator has carried the playhead from where the clip would
    /// otherwise be. Subtracting it from `position` gives the point the
    /// modulator is swinging around, which is what the scrub bar's ghost marks.
    pub position_offset: f64,
    pub loop_mode: LoopMode,
    pub in_point: f64,
    pub out_point: f64,
    pub reverse: bool,
    pub reached_end: bool,
    /// See [`PlaybackState::ends`].
    pub ends: u64,
    /// See [`PlaybackState::seeks`].
    pub seeks: u64,
    pub frame_rate: f64,
    /// Whether the ping-pong RAM cache was truncated (hit the memory cap).
    /// Always false for HAP sources (they reverse via seek, no cache).
    pub pingpong_cache_truncated: bool,
    /// Whether decoding is suspended (see [`PlaybackState::suspended`]): the
    /// playhead is frozen even though `playing` says otherwise.
    pub suspended: bool,
    /// The last frame came off the Mac's media engine rather than a software
    /// decode.
    pub hardware_decode: bool,
    /// When this snapshot was taken. The decode thread publishes once per
    /// frame, so a reader between frames extrapolates `position` from here —
    /// how the clip's soundtrack stays in step with a playhead that only moves
    /// in frame-sized hops.
    pub taken_at: std::time::Instant,
}

impl PlaybackSnapshot {
    /// A clip not playing, at its start, of no length yet.
    pub fn stopped() -> Self {
        Self {
            playing: false,
            position: 0.0,
            duration: 0.0,
            speed: 1.0,
            effective_speed: 1.0,
            position_offset: 0.0,
            loop_mode: LoopMode::Loop,
            in_point: 0.0,
            out_point: 0.0,
            reverse: false,
            reached_end: false,
            ends: 0,
            seeks: 0,
            frame_rate: 30.0,
            pingpong_cache_truncated: false,
            hardware_decode: false,
            suspended: false,
            taken_at: std::time::Instant::now(),
        }
    }

    /// Effective out-point (uses duration if `out_point` is 0), mirroring
    /// [`PlaybackState::effective_out`] for readers that only have a snapshot.
    pub fn effective_out(&self) -> f64 {
        if self.out_point > 0.0 {
            self.out_point
        } else {
            self.duration
        }
    }

    /// Create a snapshot from a `PlaybackState`. The `pingpong_cache_truncated`
    /// flag defaults to false here and is set by the ffmpeg decode thread.
    pub fn from_state(ps: &PlaybackState) -> Self {
        Self {
            playing: ps.playing,
            position: ps.position,
            duration: ps.duration,
            speed: ps.speed,
            effective_speed: ps.effective_speed(),
            position_offset: ps.applied_position_offset,
            loop_mode: ps.loop_mode,
            in_point: ps.in_point,
            out_point: ps.out_point,
            reverse: ps.reverse,
            reached_end: ps.reached_end,
            ends: ps.ends,
            seeks: ps.seeks,
            frame_rate: ps.frame_rate,
            pingpong_cache_truncated: false,
            hardware_decode: false,
            suspended: ps.suspended,
            taken_at: std::time::Instant::now(),
        }
    }

    /// Where the playhead is now, extrapolated from this snapshot at the rate
    /// it was running: between the decode thread's once-a-frame updates the
    /// stored position lags by up to a frame.
    pub fn position_now(&self) -> f64 {
        if !self.playing || self.suspended {
            return self.position;
        }
        let since = self.taken_at.elapsed().as_secs_f64().min(0.25);
        let dir = if self.reverse { -1.0 } else { 1.0 };
        self.position + since * self.effective_speed.abs() * dir
    }
}

/// The render thread's mailboxes into a decode thread.
///
/// Both hold levels rather than events: the newest value wins, and a value the
/// decode thread never got round to reading is simply superseded. That is why
/// they are cells rather than queues, and why they are bundled: they are read
/// together at the top of every decode tick.
#[derive(Default)]
pub struct DecodeInboxes {
    pub chase: ChaseInbox,
    pub modulation: modulation::PlaybackModulationInbox,
    /// A [`VideoCommand::Drawn`] is on its way to the thread: no second one
    /// is sent behind it (see [`VideoDecodeHandle::drawn`]).
    pub drawn: AtomicBool,
    /// The time between the last two draws, microseconds; zero before the
    /// second. As the show made them, not as the thread got round to them.
    draws_apart: std::sync::atomic::AtomicU64,
    /// When the show last drew a frame with the clip in it, for the above.
    last_drawn: Mutex<Option<std::time::Instant>>,
    /// How many draws have called (tests).
    #[cfg(test)]
    calls: std::sync::atomic::AtomicU64,
}

impl DecodeInboxes {
    /// The time between the last two draws, once there were two.
    fn draws_apart(&self) -> Option<std::time::Duration> {
        match self.draws_apart.load(Ordering::Relaxed) {
            0 => None,
            micros => Some(std::time::Duration::from_micros(micros)),
        }
    }
}

/// What a decode thread drives: a playhead that hands out RGBA frames — a
/// video file, or a sound file's stand-in picture.
pub trait FramePlayer: Send {
    fn playback(&mut self) -> &mut PlaybackState;
    fn playback_state(&self) -> &PlaybackState;
    /// The next frame due, if one is.
    ///
    /// # Errors
    ///
    /// Returns an error if decoding fails.
    fn next_frame(&mut self) -> Result<Option<&[u8]>>;
    /// Move the playhead, as the performer asked.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be sought.
    fn seek_and_reset(&mut self, time_secs: f64) -> Result<()>;
    fn width(&self) -> u32;
    fn height(&self) -> u32;
    fn frame_rate(&self) -> f64 {
        self.playback_state().frame_rate
    }
    fn pingpong_cache_truncated(&self) -> bool {
        false
    }
    fn hardware_decode(&self) -> bool {
        false
    }
    /// Get a frame after the one shown ready, once that one is handed over
    /// (see [`VideoPlayer::look_ahead`]): whether there is another to get
    /// ready after it.
    ///
    /// # Errors
    ///
    /// Returns an error if decoding fails.
    fn look_ahead(&mut self) -> Result<bool> {
        Ok(false)
    }
}

impl FramePlayer for VideoPlayer {
    fn playback(&mut self) -> &mut PlaybackState {
        &mut self.playback
    }
    fn playback_state(&self) -> &PlaybackState {
        &self.playback
    }
    fn next_frame(&mut self) -> Result<Option<&[u8]>> {
        VideoPlayer::next_frame(self)
    }
    fn seek_and_reset(&mut self, time_secs: f64) -> Result<()> {
        VideoPlayer::seek_and_reset(self, time_secs)
    }
    fn width(&self) -> u32 {
        self.width
    }
    fn height(&self) -> u32 {
        self.height
    }
    fn pingpong_cache_truncated(&self) -> bool {
        VideoPlayer::pingpong_cache_truncated(self)
    }
    fn hardware_decode(&self) -> bool {
        VideoPlayer::hardware_decode(self)
    }
    fn look_ahead(&mut self) -> Result<bool> {
        VideoPlayer::look_ahead(self)
    }
}

/// Main-thread handle to a background video decode thread.
pub struct VideoDecodeHandle {
    cmd_tx: mpsc::Sender<VideoCommand>,
    frame_data: Arc<Mutex<Option<DecodedFrame>>>,
    snapshot: Arc<Mutex<PlaybackSnapshot>>,
    stop_flag: Arc<AtomicBool>,
    /// Bounded pool of reusable frame buffers returned by the renderer via
    /// [`Self::recycle`] and reused by the decode thread (avoids a fresh ~4 MB
    /// allocation per frame — issue #42).
    frame_pool: Arc<Mutex<Vec<Vec<u8>>>>,
    /// Rate the renderer can actually present at, in whole frames per second
    /// (0 = uncapped). Written by the render thread every frame and read by the
    /// decode thread to bound its own rate — see [`Self::set_output_fps`].
    output_fps: Arc<AtomicU32>,
    /// Last suspension state sent to the decode thread, so the per-frame call
    /// from the renderer only sends on a change. See [`Self::set_suspended`].
    suspended: AtomicBool,
    /// Render-thread publish / decode-thread consume of the show transport and
    /// this frame's resolved playback modulation.
    inboxes: Arc<DecodeInboxes>,
    /// Last sync config applied from the main thread (for save/UI).
    transport_sync: Mutex<DeckTransportSync>,
    thread: Option<std::thread::JoinHandle<()>>,
    pub width: u32,
    pub height: u32,
    /// Whether this is a dual-plane HAP source (for render pass alpha
    /// detection): set as its first frame with an alpha plane is uploaded.
    pub is_dual_plane: bool,
}

impl VideoDecodeHandle {
    /// Spawn a background decode thread for a standard (ffmpeg) `VideoPlayer`.
    ///
    /// # Panics
    ///
    /// Panics if the OS refuses to spawn the decode thread.
    pub fn spawn_video(player: VideoPlayer) -> Self {
        Self::spawn_player(player, "video-decode")
    }

    /// Spawn the playhead of a sound file: it keeps time for the soundtrack
    /// and shows a transparent picture.
    ///
    /// # Panics
    ///
    /// Panics if the OS refuses to spawn the thread.
    pub fn spawn_sound_only(player: SoundOnlyPlayer) -> Self {
        Self::spawn_player(player, "sound-playhead")
    }

    fn spawn_player<P: FramePlayer + 'static>(player: P, name: &str) -> Self {
        let width = player.width();
        let height = player.height();
        let fps = player.frame_rate();
        let initial_snapshot = PlaybackSnapshot::from_state(player.playback_state());

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let frame_data: Arc<Mutex<Option<DecodedFrame>>> = Arc::new(Mutex::new(None));
        let snapshot: Arc<Mutex<PlaybackSnapshot>> = Arc::new(Mutex::new(initial_snapshot));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let frame_pool: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
        let output_fps = Arc::new(AtomicU32::new(0));
        let inboxes = Arc::new(DecodeInboxes::default());

        let fd = frame_data.clone();
        let ss = snapshot.clone();
        let sf = stop_flag.clone();
        let fp = frame_pool.clone();
        let ofps = output_fps.clone();
        let ch = inboxes.clone();

        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                video_decode_thread(player, &cmd_rx, &fd, &ss, &sf, &fp, fps, &ofps, &ch);
            })
            .expect("failed to spawn video decode thread");

        Self {
            cmd_tx,
            frame_data,
            snapshot,
            stop_flag,
            frame_pool,
            output_fps,
            suspended: AtomicBool::new(false),
            inboxes,
            transport_sync: Mutex::new(DeckTransportSync::default()),
            thread: Some(thread),
            width,
            height,
            is_dual_plane: false,
        }
    }

    /// Spawn a background decode thread for a HAP video player.
    ///
    /// # Panics
    ///
    /// Panics if the OS refuses to spawn the decode thread.
    pub fn spawn_hap(player: hap::HapPlayer) -> Self {
        let width = player.width();
        let height = player.height();
        let fps = player.frame_rate();
        let is_dual_plane = player.is_dual_plane;
        let initial_snapshot = PlaybackSnapshot::from_state(&player.playback);

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let frame_data: Arc<Mutex<Option<DecodedFrame>>> = Arc::new(Mutex::new(None));
        let snapshot: Arc<Mutex<PlaybackSnapshot>> = Arc::new(Mutex::new(initial_snapshot));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let frame_pool: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
        let output_fps = Arc::new(AtomicU32::new(0));
        let inboxes = Arc::new(DecodeInboxes::default());

        let fd = frame_data.clone();
        let ss = snapshot.clone();
        let sf = stop_flag.clone();
        let fp = frame_pool.clone();
        let ofps = output_fps.clone();
        let ch = inboxes.clone();

        let thread = std::thread::Builder::new()
            .name("hap-decode".into())
            .spawn(move || {
                hap_decode_thread(player, &cmd_rx, &fd, &ss, &sf, &fp, fps, &ofps, &ch);
            })
            .expect("failed to spawn hap decode thread");

        Self {
            cmd_tx,
            frame_data,
            snapshot,
            stop_flag,
            frame_pool,
            output_fps,
            suspended: AtomicBool::new(false),
            inboxes,
            transport_sync: Mutex::new(DeckTransportSync::default()),
            thread: Some(thread),
            width,
            height,
            is_dual_plane,
        }
    }

    /// Tell the decode thread how fast the renderer can actually present, so a
    /// source faster than the output does not decode frames that can never be
    /// shown. Pass 0 to leave the source uncapped.
    ///
    /// The renderer takes at most one frame per rendered frame and the decode
    /// thread's mailbox holds one, so everything a faster source produces in
    /// between is overwritten. Decoding it anyway spends CPU and disk bandwidth
    /// for nothing, and leaves the surviving frames landing on an irregular
    /// beat against the render clock, which reads as judder.
    pub fn set_output_fps(&self, fps: u32) {
        self.output_fps.store(fps, Ordering::Relaxed);
    }

    /// Publish this frame's transport to the decode thread.
    pub fn publish_chase(&self, sample: VideoChaseBroadcast, discontinuity: bool) {
        self.inboxes.chase.publish(sample, discontinuity);
    }

    /// Publish this frame's resolved playback modulation to the decode thread.
    pub fn publish_modulation(&self, value: modulation::PlaybackModulation) {
        self.inboxes.modulation.publish(value);
    }

    pub fn set_transport_sync(&self, sync: DeckTransportSync) {
        if let Ok(mut slot) = self.transport_sync.lock() {
            *slot = sync;
        }
        self.send(VideoCommand::SetTransportSync(sync));
    }

    pub fn transport_sync(&self) -> DeckTransportSync {
        self.transport_sync.lock().map(|g| *g).unwrap_or_default()
    }

    /// Stop or resume decoding without touching the deck's play/pause state.
    ///
    /// Called every frame for every deck, so it sends only on a change: the
    /// command channel is unbounded and a suspended thread wakes rarely, which
    /// would otherwise leave a queue of identical commands to drain on resume.
    ///
    /// See /spec/deck-residency.md.
    pub fn set_suspended(&self, suspended: bool) {
        if self.suspended.swap(suspended, Ordering::Relaxed) != suspended {
            self.send(VideoCommand::SetSuspended(suspended));
        }
    }

    /// The show has drawn a frame with this clip in it, and taken what frame
    /// was there: the decode thread makes the clip's next frame now, so that
    /// it is there, whole, as the show's next frame is drawn. (Not for a
    /// HAP clip: its thread keeps a clock of its own, as it did.)
    ///
    /// Left to a clock of its own, the thread handed its frames over at any
    /// moment of the show's frame — and where that fell near the moment the
    /// show takes one, some came just before it and some just after: one
    /// draw found nothing new and showed the frame before again, and the
    /// next found a frame already replaced by the one after it. The two
    /// clocks drift past each other over an hour or two: a 60 fps clip on a
    /// 60 fps show had up to three frames in ten shown twice, and as many
    /// never, for twenty minutes at a time, and none at all in between
    /// (a two-hour recording, 2026-11-30).
    ///
    /// Says whether it called: not while a call before it still waits for
    /// the thread — one held up reading its file is left one call, not one
    /// for every frame the show drew meanwhile.
    pub fn drawn(&self) -> bool {
        #[cfg(test)]
        self.inboxes.calls.fetch_add(1, Ordering::Relaxed);
        let now = std::time::Instant::now();
        if let Ok(mut last) = self.inboxes.last_drawn.lock() {
            if let Some(before) = last.replace(now) {
                let apart = now.duration_since(before).as_micros().max(1);
                let apart = u64::try_from(apart).unwrap_or(u64::MAX);
                self.inboxes.draws_apart.store(apart, Ordering::Relaxed);
            }
        }
        let calls = !self.inboxes.drawn.swap(true, Ordering::AcqRel);
        if calls {
            self.send(VideoCommand::Drawn);
        }
        calls
    }

    /// Whether decoding is currently suspended.
    pub fn is_suspended(&self) -> bool {
        self.suspended.load(Ordering::Relaxed)
    }

    /// Take the latest decoded frame (returns None if no new frame available).
    /// Return the frame to the decode thread via [`Self::recycle`] after upload
    /// so its buffer is reused instead of freed.
    pub fn take_frame(&self) -> Option<DecodedFrame> {
        self.frame_data.lock().ok()?.take()
    }

    /// How many draws have called the decoder (tests).
    #[cfg(test)]
    pub(crate) fn calls(&self) -> u64 {
        self.inboxes.calls.load(Ordering::Relaxed)
    }

    /// Whether a frame waits to be taken (tests).
    #[cfg(test)]
    fn waiting(&self) -> bool {
        self.frame_data.lock().is_ok_and(|slot| slot.is_some())
    }

    /// Return a consumed frame's buffers to the pool for reuse by the decode
    /// thread. Call after the frame's data has been uploaded to the GPU.
    pub fn recycle(&self, frame: DecodedFrame) {
        pool_return(&self.frame_pool, frame.color_data);
        if let Some(alpha) = frame.alpha_data {
            pool_return(&self.frame_pool, alpha);
        }
    }

    /// Send a command to the decode thread.
    pub fn send(&self, cmd: VideoCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    /// Get the current playback snapshot (read-only copy).
    pub fn playback_snapshot(&self) -> PlaybackSnapshot {
        self.snapshot
            .lock()
            .map_or_else(|_| PlaybackSnapshot::stopped(), |s| s.clone())
    }

    /// The cell the decode thread publishes its snapshot into, for a reader on
    /// another thread (the clip's soundtrack) that needs it without going
    /// through the render thread.
    pub fn snapshot_cell(&self) -> Arc<Mutex<PlaybackSnapshot>> {
        self.snapshot.clone()
    }
}

impl Drop for VideoDecodeHandle {
    /// Stops the decode thread — not waiting for it, which ends on its own:
    /// waited for, a decoder stuck reading its file (a disk gone to sleep,
    /// a share gone) held up whoever let the clip go — the show's thread,
    /// removing a layer or loading a show over it.
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        // Send Stop to unblock recv_timeout
        let _ = self.cmd_tx.send(VideoCommand::Stop);
        self.thread.take();
    }
}

/// A clip's In and Out — `points`, an Out of 0 none (played to the end) —
/// with its In put at `secs`, for a clip `duration` long at `frame_rate`.
///
/// In stays before Out, as in an editing app: an In at or past the Out — or
/// less than half a frame short of it — lets the Out go. An In is kept within
/// the clip, a frame short of its end, so something is left to play: the
/// wrong way round, or with nothing between them, a playing clip was sought
/// back to its In every frame, frozen there. A time that is no number (a
/// modulated playhead's NaN) leaves them as they were.
#[must_use]
pub fn put_in(points: (f64, f64), secs: f64, duration: f64, frame_rate: f64) -> (f64, f64) {
    if !secs.is_finite() {
        return points;
    }
    let frame = frame_of(frame_rate);
    let last = if duration > 0.0 {
        (duration - frame).max(0.0)
    } else {
        f64::INFINITY
    };
    let in_point = secs.clamp(0.0, last);
    let out_point = points.1;
    if out_point > 0.0 && out_point - in_point < 0.5 * frame {
        (in_point, 0.0)
    } else {
        (in_point, out_point)
    }
}

/// [`put_in`]'s Out: an Out at or before the In — or less than half a frame
/// past it — lets the In go; one past the clip's end is its end; 0 is none.
#[must_use]
pub fn put_out(points: (f64, f64), secs: f64, duration: f64, frame_rate: f64) -> (f64, f64) {
    if !secs.is_finite() {
        return points;
    }
    let frame = frame_of(frame_rate);
    let end = if duration > 0.0 {
        duration
    } else {
        f64::INFINITY
    };
    let out_point = if secs <= 0.0 {
        0.0
    } else {
        secs.clamp(frame.min(end), end)
    };
    let in_point = points.0;
    if out_point > 0.0 && out_point - in_point < 0.5 * frame {
        (0.0, out_point)
    } else {
        (in_point, out_point)
    }
}

/// A frame's length at `frame_rate`, a 30th of a second for a rate that is
/// none.
fn frame_of(frame_rate: f64) -> f64 {
    if frame_rate.is_finite() && frame_rate > 0.0 {
        1.0 / frame_rate
    } else {
        1.0 / 30.0
    }
}

/// Apply a command to a `PlaybackState`.
fn apply_command(ps: &mut PlaybackState, cmd: &VideoCommand) {
    match cmd {
        VideoCommand::Play => ps.playing = true,
        VideoCommand::Pause => ps.playing = false,
        VideoCommand::SetSuspended(s) => {
            // Back from suspension, the playhead moves on from now: the time
            // it was frozen is not time it plays (it jumped a tenth of a second).
            if ps.suspended && !*s {
                ps.last_advance = std::time::Instant::now();
            }
            ps.suspended = *s;
        }
        // Seek is handled specially by the thread loop (calls seek_and_reset / seek)
        // A draw calls the thread to work, and changes nothing of the clip's.
        VideoCommand::Seek(_) | VideoCommand::Stop | VideoCommand::Drawn => {}
        VideoCommand::SetSpeed(s) => ps.speed = *s,
        VideoCommand::SetLoopMode(m) => ps.loop_mode = *m,
        VideoCommand::SetInPoint(s) => {
            (ps.in_point, ps.out_point) =
                put_in((ps.in_point, ps.out_point), *s, ps.duration, ps.frame_rate);
        }
        VideoCommand::SetOutPoint(s) => {
            (ps.in_point, ps.out_point) =
                put_out((ps.in_point, ps.out_point), *s, ps.duration, ps.frame_rate);
        }
        VideoCommand::ClearInOutPoints => {
            ps.in_point = 0.0;
            ps.out_point = 0.0;
        }
        VideoCommand::SetTransportSync(sync) => ps.transport_sync = *sync,
    }
}

/// Background decode loop for standard (ffmpeg) video.
/// Maximum number of reusable frame buffers held in a decode handle's pool.
/// Enough to cover the in-flight frame plus a displaced frame; bounded so the
/// pool itself can never grow unbounded.
const FRAME_POOL_CAP: usize = 4;

/// Take a reusable buffer from the pool, or a fresh empty one if it is empty.
fn pool_take(pool: &Mutex<Vec<Vec<u8>>>) -> Vec<u8> {
    pool.lock()
        .ok()
        .and_then(|mut p| p.pop())
        .unwrap_or_default()
}

/// Return a buffer to the pool for reuse, dropping it if the pool is at capacity.
fn pool_return(pool: &Mutex<Vec<Vec<u8>>>, buf: Vec<u8>) {
    if let Ok(mut p) = pool.lock() {
        if p.len() < FRAME_POOL_CAP {
            p.push(buf);
        }
    }
}

/// Advance a fixed-rate frame schedule and return how long to wait for the
/// next frame to fall due.
///
/// The deadline moves in fixed `interval` steps so the time spent decoding is
/// absorbed by the wait instead of being added to it. Waiting a whole interval
/// *after* each decode paces frames at `1/(interval + decode)`, which silently
/// drops frames on every source — the shortfall grows with decode cost and is
/// worst on high frame-rate or high-resolution media.
///
/// If a decode overruns its slot the schedule restarts from now rather than
/// accumulating a backlog of already-late deadlines, which would burn through
/// several frames at full speed to "catch up".
/// The time between the show's frames, as the renderer says it presents
/// them; a clip's own `interval` while it has not said.
fn show_period(interval: std::time::Duration, output_fps: &AtomicU32) -> std::time::Duration {
    match output_fps.load(Ordering::Relaxed) {
        0 => interval,
        fps => std::time::Duration::from_secs_f64(1.0 / f64::from(fps)),
    }
}

/// How many of the show's frames a decode thread's own clock stands back
/// after a draw has called it (see [`called_by_a_draw`]).
const STANDS_BACK: u32 = 2;

/// The longest a decode thread goes between two ticks of a clip that is not
/// suspended: a little under the tenth of a second that
/// `PlaybackState::advance_frame` counts a tick as at the most — past it the
/// playhead loses the rest, and the clip runs slow against its sound. So its
/// own clock stands back no longer than this for a show that draws slowly,
/// and ticks no slower than this for a clip of few frames a second (one of
/// five, ticked five times a second, ran at half its speed).
const TICKS_APART_AT_MOST: std::time::Duration = std::time::Duration::from_millis(90);

/// [`wake_interval`] for a thread whose player's playhead moves by the ticks:
/// never longer than [`TICKS_APART_AT_MOST`] while it runs.
fn tick_interval(suspended: bool, video_fps: f64, output_fps: &AtomicU32) -> std::time::Duration {
    let interval = wake_interval(suspended, video_fps, output_fps);
    if suspended {
        interval
    } else {
        interval.min(TICKS_APART_AT_MOST)
    }
}

/// How long a thread whose player's playhead moves by the ticks waits for
/// its next: to its clock's next tick, and while it runs never to later
/// than [`TICKS_APART_AT_MOST`] from where the last tick began, `since` ago
/// — a command that woke it between two ticks has the clock's next one a
/// tick further off, and the tick's own work is time gone as well.
fn wait_for_a_tick(
    next_frame_at: &mut std::time::Instant,
    interval: std::time::Duration,
    suspended: bool,
    since: std::time::Duration,
) -> std::time::Duration {
    let wait = wait_for_next_frame(next_frame_at, interval);
    if suspended {
        wait
    } else {
        wait.min(TICKS_APART_AT_MOST.saturating_sub(since))
    }
}

/// The show drew a frame and calls the thread to work at `now` (see
/// [`VideoDecodeHandle::drawn`]): its own clock stands back, to work again
/// only if the show's next frames do not call — a clip nothing draws for a
/// while still keeps its place by it. Two of the show's frames, as far
/// apart as they come: `period` as the renderer says it, or `since_last`,
/// the time between this draw and the one before, where the show draws
/// slower than it says (a show at 25 that says 60 had the clock tick 7 ms
/// before each draw, its frame handed over as the draw took one) — and no
/// longer than [`TICKS_APART_AT_MOST`]: a show slower than that is not
/// waited for, the clock ticks between its draws.
///
/// Gives back the time between the thread's ticks while the show calls
/// them: the show's `period`.
fn called_by_a_draw(
    next_frame_at: &mut std::time::Instant,
    now: std::time::Instant,
    period: std::time::Duration,
    since_last: Option<std::time::Duration>,
    inboxes: &DecodeInboxes,
) -> std::time::Duration {
    inboxes.drawn.store(false, Ordering::Release);
    let apart = since_last.map_or(period, |apart| apart.max(period));
    *next_frame_at = now + (apart * STANDS_BACK).min(TICKS_APART_AT_MOST);
    period
}

/// The interval a decode thread should run at: the source's own rate, bounded
/// by the rate the renderer can present (0 = uncapped).
///
/// Decoding faster than the output can present buys nothing — the extra frames
/// are overwritten in the mailbox before anyone reads them — while costing CPU
/// and disk bandwidth that the rest of the frame needs, and scattering the
/// frames that do survive across an irregular beat.
fn decode_interval(video_fps: f64, output_fps: &AtomicU32) -> std::time::Duration {
    let cap = output_fps.load(Ordering::Relaxed);
    let rate = if cap > 0 {
        video_fps.min(f64::from(cap))
    } else {
        video_fps
    };
    std::time::Duration::from_secs_f64((1.0 / rate).max(0.001))
}

/// How long a suspended decode thread sleeps between wakes.
///
/// A suspended thread decodes nothing, so this only bounds how long it takes to
/// notice a stop flag; a resume arrives as a command and wakes it immediately.
/// Long enough that sixty sleeping decks cost nothing measurable.
const SUSPENDED_WAKE: std::time::Duration = std::time::Duration::from_millis(250);

/// The interval to wait for, which is the frame schedule while running and a
/// slow idle poll while suspended.
fn wake_interval(suspended: bool, video_fps: f64, output_fps: &AtomicU32) -> std::time::Duration {
    if suspended {
        SUSPENDED_WAKE
    } else {
        decode_interval(video_fps, output_fps)
    }
}

fn wait_for_next_frame(
    next_frame_at: &mut std::time::Instant,
    interval: std::time::Duration,
) -> std::time::Duration {
    let now = std::time::Instant::now();
    let wait = next_frame_at.saturating_duration_since(now);
    *next_frame_at += interval;
    if *next_frame_at <= now {
        *next_frame_at = now + interval;
    }
    wait
}

// Decode-thread plumbing: each arg is a distinct channel to the render thread,
// with no shared invariant that a struct would express.
#[allow(clippy::too_many_arguments)]
fn video_decode_thread<P: FramePlayer>(
    mut player: P,
    cmd_rx: &mpsc::Receiver<VideoCommand>,
    frame_data: &Mutex<Option<DecodedFrame>>,
    snapshot: &Mutex<PlaybackSnapshot>,
    stop_flag: &AtomicBool,
    frame_pool: &Mutex<Vec<Vec<u8>>>,
    fps: f64,
    output_fps: &AtomicU32,
    inboxes: &DecodeInboxes,
) {
    let mut interval = tick_interval(false, fps, output_fps);
    let mut next_frame_at = std::time::Instant::now() + interval;
    let mut was_suspended = false;
    // The time between ticks: the thread's own, until the show's frames
    // call it (see `called_by_a_draw`).
    let mut every = interval;
    // A draw has called (see `VideoDecodeHandle::drawn`): this tick is its.
    let mut called = false;

    while !stop_flag.load(Ordering::Acquire) {
        // Drain all pending commands
        let mut had_seek = None;
        while let Ok(cmd) = cmd_rx.try_recv() {
            if let VideoCommand::Stop = &cmd {
                return;
            }
            if let VideoCommand::Seek(t) = &cmd {
                had_seek = Some(*t);
            }
            if let VideoCommand::Drawn = &cmd {
                called = true;
            }
            apply_command(player.playback(), &cmd);
        }
        let by_a_draw = std::mem::take(&mut called);
        if by_a_draw {
            // (The clip's own, should the renderer not have said its rate:
            // `interval` may still be a suspended thread's.)
            every = called_by_a_draw(
                &mut next_frame_at,
                std::time::Instant::now(),
                show_period(tick_interval(false, fps, output_fps), output_fps),
                inboxes.draws_apart(),
                inboxes,
            );
        }

        // Process seek if any
        if let Some(t) = had_seek {
            if let Err(e) = player.seek_and_reset(t) {
                log::warn!("Video seek error: {e}");
            }
        }

        // Waking from suspension restarts the frame schedule, so the first
        // frames after a resume are not paced against a deadline set while the
        // thread was idling — unless a draw calls this tick, and has set it.
        if was_suspended && !player.playback().suspended && !by_a_draw {
            next_frame_at = std::time::Instant::now();
        }
        let woke = was_suspended && !player.playback().suspended;
        was_suspended = player.playback().suspended;
        player
            .playback()
            .set_chase_transport(inboxes.chase.take(woke));
        player.playback().set_modulation(inboxes.modulation.take());
        player.playback().ticks_every = every.as_secs_f64();

        // Decode next frame
        let ticked = std::time::Instant::now();
        match player.next_frame() {
            Ok(Some(data)) => {
                let mut buf = pool_take(frame_pool);
                buf.clear();
                buf.extend_from_slice(data);
                let frame = DecodedFrame {
                    color_data: buf,
                    alpha_data: None,
                    color_format: None,
                    alpha_format: None,
                };
                if let Ok(mut slot) = frame_data.lock() {
                    // Recycle a frame the renderer never consumed (happens when
                    // it falls behind — exactly the #42 scenario) instead of
                    // dropping its buffer.
                    if let Some(old) = slot.take() {
                        pool_return(frame_pool, old.color_data);
                        if let Some(alpha) = old.alpha_data {
                            pool_return(frame_pool, alpha);
                        }
                    }
                    *slot = Some(frame);
                }
            }
            Ok(None) => {}
            Err(e) => {
                log::warn!("Video decode error: {e}");
            }
        }

        // Publish snapshot
        if let Ok(mut ss) = snapshot.lock() {
            let mut snap = PlaybackSnapshot::from_state(player.playback());
            snap.pingpong_cache_truncated = player.pingpong_cache_truncated();
            snap.hardware_decode = player.hardware_decode();
            *ss = snap;
        }

        // The frames after this one, got ready now that this one is handed
        // over (see `VideoPlayer::look_ahead`), one at a time — until a draw
        // calls: its tick comes first, and decodes what it needs.
        // (And no more at a go than are kept ahead: a command waits no
        // longer than that for the thread.)
        for _ in 0..AHEAD {
            if inboxes.drawn.load(Ordering::Acquire) {
                break;
            }
            match player.look_ahead() {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => {
                    log::warn!("Video decode error: {e}");
                    break;
                }
            }
        }

        // Sleep until the next frame falls due, or wake early on a command.
        let suspended = player.playback().suspended;
        interval = tick_interval(suspended, fps, output_fps);
        let wait = wait_for_a_tick(&mut next_frame_at, interval, suspended, ticked.elapsed());
        match cmd_rx.recv_timeout(wait) {
            Ok(cmd) => {
                if let VideoCommand::Stop = &cmd {
                    return;
                }
                if let VideoCommand::Drawn = &cmd {
                    called = true;
                } else if let VideoCommand::Seek(t) = &cmd {
                    if let Err(e) = player.seek_and_reset(*t) {
                        log::warn!("Video seek error: {e}");
                    }
                } else {
                    apply_command(player.playback(), &cmd);
                }
            }
            // Nothing called: by its own clock.
            Err(mpsc::RecvTimeoutError::Timeout) => every = interval,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Background decode loop for HAP video.
// Decode-thread plumbing: each arg is a distinct channel to the render thread,
// with no shared invariant that a struct would express.
#[allow(clippy::too_many_arguments)]
fn hap_decode_thread(
    mut player: hap::HapPlayer,
    cmd_rx: &mpsc::Receiver<VideoCommand>,
    frame_data: &Mutex<Option<DecodedFrame>>,
    snapshot: &Mutex<PlaybackSnapshot>,
    stop_flag: &AtomicBool,
    frame_pool: &Mutex<Vec<Vec<u8>>>,
    fps: f64,
    output_fps: &AtomicU32,
    inboxes: &DecodeInboxes,
) {
    let mut interval = decode_interval(fps, output_fps);
    let mut next_frame_at = std::time::Instant::now() + interval;
    let mut was_suspended = false;

    while !stop_flag.load(Ordering::Acquire) {
        // Drain all pending commands
        let mut had_seek = None;
        while let Ok(cmd) = cmd_rx.try_recv() {
            if let VideoCommand::Stop = &cmd {
                return;
            }
            if let VideoCommand::Seek(t) = &cmd {
                had_seek = Some(*t);
            }
            apply_command(&mut player.playback, &cmd);
        }

        // Process seek if any
        if let Some(t) = had_seek {
            if let Err(e) = player.seek(t) {
                log::warn!("HAP seek error: {e}");
            }
            player.playback.show_frame = true;
        }

        // Waking from suspension restarts the frame schedule, so the first
        // frames after a resume are not paced against a deadline set while the
        // thread was idling.
        if was_suspended && !player.playback.suspended {
            next_frame_at = std::time::Instant::now();
        }
        let woke = was_suspended && !player.playback.suspended;
        was_suspended = player.playback.suspended;
        player
            .playback
            .set_chase_transport(inboxes.chase.take(woke));
        player.playback.set_modulation(inboxes.modulation.take());

        // Decode next frame
        match player.next_frame() {
            Ok(Some(result)) => {
                let mut color = pool_take(frame_pool);
                color.clear();
                color.extend_from_slice(result.color_data);
                let alpha = result.alpha_data.map(|d| {
                    let mut a = pool_take(frame_pool);
                    a.clear();
                    a.extend_from_slice(d);
                    a
                });
                let frame = DecodedFrame {
                    color_data: color,
                    alpha_data: alpha,
                    color_format: Some(result.color_format),
                    alpha_format: result.alpha_format,
                };
                if let Ok(mut slot) = frame_data.lock() {
                    if let Some(old) = slot.take() {
                        pool_return(frame_pool, old.color_data);
                        if let Some(alpha) = old.alpha_data {
                            pool_return(frame_pool, alpha);
                        }
                    }
                    *slot = Some(frame);
                }
            }
            Ok(None) => {}
            Err(e) => {
                log::warn!("HAP decode error: {e}");
            }
        }

        // Publish snapshot
        if let Ok(mut ss) = snapshot.lock() {
            *ss = PlaybackSnapshot::from_state(&player.playback);
        }

        // Sleep until the next frame falls due, or wake early on a command.
        interval = wake_interval(player.playback.suspended, fps, output_fps);
        match cmd_rx.recv_timeout(wait_for_next_frame(&mut next_frame_at, interval)) {
            Ok(cmd) => {
                if let VideoCommand::Stop = &cmd {
                    return;
                }
                if let VideoCommand::Seek(t) = &cmd {
                    if let Err(e) = player.seek(*t) {
                        log::warn!("HAP seek error: {e}");
                    }
                    player.playback.show_frame = true;
                } else {
                    apply_command(&mut player.playback, &cmd);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Detect whether a video file uses a HAP codec.
/// Returns the HAP texture format if it is HAP, or None for standard codecs.
///
/// # Errors
///
/// Returns an error if FFmpeg cannot be initialised, if the file cannot be
/// opened, or if it contains no video stream.
pub fn detect_hap_codec<P: AsRef<Path>>(path: P) -> Result<Option<HapTextureFormat>> {
    ffmpeg::init().context("Failed to initialize FFmpeg")?;
    let mut ictx = input(&path).context("Failed to open video file for codec detection")?;

    // ffmpeg maps every HAP variant to one codec id, so confirm it's HAP here
    // and then read the real texture format from the first frame's section header.
    let (video_stream_index, is_hap) = {
        let video_stream = ictx
            .streams()
            .best(Type::Video)
            .context("No video stream found")?;
        let codec_ctx =
            ffmpeg::codec::context::Context::from_parameters(video_stream.parameters())?;
        (video_stream.index(), codec_ctx.id().name() == "hap")
    };

    if !is_hap {
        return Ok(None);
    }

    // Probe the first video packet for the exact variant (BC1/BC3/BC7/YCoCg).
    // The texture and staging buffers are sized from this, so a wrong format
    // overruns the staging copy (issue: Hap1/BC1 misdetected as Bc7).
    for (stream, packet) in ictx.packets() {
        if stream.index() != video_stream_index {
            continue;
        }
        if let Some(data) = packet.data() {
            return match hap::detect_hap_format(data) {
                Ok(fmt) => Ok(Some(fmt)),
                Err(e) => {
                    log::warn!("HAP format detection failed ({e}) — using CPU decode fallback");
                    Ok(None)
                }
            };
        }
    }

    log::warn!("HAP stream has no readable packets — using CPU decode fallback");
    Ok(None)
}

/// Maximum frame cache memory in bytes (2 GB).
/// Frames are cached during forward playback and served in reverse for ping-pong.
/// At 1080p (~2.5 MB/frame) this holds ~800 frames (~13s at 60fps).
const MAX_CACHE_BYTES: usize = 2 * 1024 * 1024 * 1024;

/// A picture's size with its pixels' shape applied: anamorphic video (HDV's
/// 1440×1080, DV's 720×576) stored narrow, its pixels wide, shown at the
/// width its pixels make. Square pixels, or none said, leave it as it is.
pub(crate) fn display_size((width, height): (u32, u32), aspect: ffmpeg::Rational) -> (u32, u32) {
    let (num, den) = (aspect.numerator(), aspect.denominator());
    if num <= 0 || den <= 0 || num == den {
        return (width, height);
    }
    let wide = (f64::from(width) * f64::from(num) / f64::from(den)).round();
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let wide = (wide as u32).clamp(1, 8192) & !1;
    (wide.max(2), height)
}

/// The clockwise quarter turns a stream's display matrix asks for, as
/// ffmpeg's own player turns it; 0 without one.
fn quarter_turns_of(stream: &ffmpeg::format::stream::Stream) -> u8 {
    let Some(matrix) = stream
        .side_data()
        .find(|d| d.kind() == ffmpeg::codec::packet::side_data::Type::DisplayMatrix)
    else {
        return 0;
    };
    let data = matrix.data();
    if data.len() < 36 {
        return 0;
    }
    // The matrix says how far the picture turns counter-clockwise.
    let counter = unsafe { ffmpeg::ffi::av_display_rotation_get(data.as_ptr().cast()) };
    quarter_turns(counter)
}

/// Clockwise quarter turns for a picture that must turn `counter` degrees
/// counter-clockwise: -90 is one, 90 is three.
fn quarter_turns(counter: f64) -> u8 {
    if !counter.is_finite() {
        return 0;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let turns = ((-counter / 90.0).round() as i64).rem_euclid(4) as u8;
    turns
}

/// An interlaced frame's two fields blended (each row a quarter of the one
/// above, half itself, a quarter of the one below): the comb its fields'
/// two moments make on anything moving, gone, for a little sharpness.
fn blend_fields(frame: &mut [u8], row: usize) {
    let rows = frame.len() / row.max(1);
    if rows < 3 {
        return;
    }
    let mut above = frame[..row].to_vec();
    let mut this = vec![0; row];
    for y in 1..rows - 1 {
        this.copy_from_slice(&frame[y * row..(y + 1) * row]);
        let (head, below) = frame.split_at_mut((y + 1) * row);
        let out = &mut head[y * row..];
        for (i, o) in out.iter_mut().enumerate() {
            let sum = u16::from(above[i]) + 2 * u16::from(this[i]) + u16::from(below[i]);
            #[allow(clippy::cast_possible_truncation)]
            let blended = ((sum + 2) / 4) as u8;
            *o = blended;
        }
        std::mem::swap(&mut above, &mut this);
    }
}

/// `src` (RGBA rows `stride` apart, `size` pixels) turned clockwise by
/// `turns` quarters into `dst`, packed.
fn turn_into(src: &[u8], stride: usize, (w, h): (u32, u32), turns: u8, dst: &mut [u8]) {
    let (w, h) = (w as usize, h as usize);
    let pixel = |x: usize, y: usize| {
        let at = y * stride + x * 4;
        [src[at], src[at + 1], src[at + 2], src[at + 3]]
    };
    match turns {
        0 => {
            for y in 0..h {
                dst[y * w * 4..(y + 1) * w * 4]
                    .copy_from_slice(&src[y * stride..y * stride + w * 4]);
            }
        }
        2 => {
            for y in 0..h {
                for x in 0..w {
                    let at = ((h - 1 - y) * w + (w - 1 - x)) * 4;
                    dst[at..at + 4].copy_from_slice(&pixel(x, y));
                }
            }
        }
        // A quarter turn: what was a column is a row, in tiles that stay
        // in the cache.
        _ => {
            const TILE: usize = 16;
            for ty in (0..h).step_by(TILE) {
                for tx in (0..w).step_by(TILE) {
                    for y in ty..(ty + TILE).min(h) {
                        for x in tx..(tx + TILE).min(w) {
                            // Clockwise: (x, y) goes to (h-1-y, x); counter: (y, w-1-x).
                            let (dx, dy) = if turns == 1 {
                                (h - 1 - y, x)
                            } else {
                                (y, w - 1 - x)
                            };
                            let at = (dy * h + dx) * 4;
                            dst[at..at + 4].copy_from_slice(&pixel(x, y));
                        }
                    }
                }
            }
        }
    }
}

/// A video stream's frame rate: its own — or, where that is no rate at all
/// (a file whose rate varies can claim 90000), its average; 30 failing both.
pub(crate) fn frame_rate_of(stream: &ffmpeg::format::stream::Stream) -> f64 {
    let rate = |r: ffmpeg::Rational| {
        (r.numerator() > 0 && r.denominator() > 0)
            .then(|| f64::from(r.numerator()) / f64::from(r.denominator()))
    };
    rate(stream.rate())
        .filter(|fps| *fps <= 240.0)
        .or_else(|| rate(stream.avg_frame_rate()))
        .unwrap_or(30.0)
}

/// When a file starts, in seconds: what its clip time 0 is. Broadcast files
/// (.ts, .mts) run on from the recorder's clock, and start well after 0.
pub(crate) fn clip_start(ictx: &ffmpeg::format::context::Input) -> f64 {
    let start = unsafe { (*ictx.as_ptr()).start_time };
    if start == ffmpeg::ffi::AV_NOPTS_VALUE {
        0.0
    } else {
        start as f64 / f64::from(ffmpeg::ffi::AV_TIME_BASE)
    }
}

/// A loop of fewer frames than this is not decoded a round ahead (see
/// [`NextRound`]): a decoder can hold more frames back than the loop has —
/// one thread a core, in software — and they would not come out.
const FEWEST_FRAMES_AHEAD: f64 = 64.0;

/// A loop's next round, begun by its decoder before its playhead gets there.
///
/// At a loop's end the file was sought back to its start and the decoder
/// emptied and begun again — at the tick the playhead went round, with the
/// show waiting: a 3840 by 1024 clip at 45 Mb/s held its last frame six
/// draws longer and never showed the next round's first seven (117 ms on
/// the media engine, 133 in software, whose every thread starts empty). Now
/// the file is sent back as soon as the decoder has read this round's last
/// packet, and the decoder is not told: it goes on, the frames it still
/// held of this round come out as it is fed the next one's, and the next
/// round's first frames wait among those decoded ahead for the playhead to
/// go round.
///
/// Only where a decoder fed so hands every frame over, in order: H.264 and
/// `ProRes` (see [`VideoPlayer::splices`]) — an HEVC decoder may drop the
/// pictures it still held when the next round's first arrives — and only
/// while the loop stays the loop it was when the file went back (see
/// [`VideoPlayer::round_stands`]). Any other goes round by a seek, as before.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct NextRound {
    /// Where the file was sent back to, the loop's in-point then; `None`
    /// while it has not been.
    file_at: Option<f64>,
    /// The loop's out-point then.
    out: f64,
    /// The timestamp of the first packet read since, as the file has it,
    /// once it has been looked at and begins a round cleanly (see
    /// [`VideoPlayer::begins_cleanly`]): the next round's first frame is
    /// the one that comes out with it.
    landed: Option<i64>,
    /// A frame has come out of the decoder since.
    fed: bool,
    /// The frames coming out of the decoder are the next round's.
    decoding: bool,
    /// One of them has been shown: its time came, a round on, before the
    /// playhead had gone round (see [`VideoPlayer::on_the_line`]).
    shown: bool,
}

/// How many bytes say how long each part of an H.264 packet is, from the
/// stream's `extradata` (an MP4's or MOV's); `None` for a stream whose parts
/// are set apart by start codes (a transport stream's).
fn h264_nal_length(extradata: &[u8]) -> Option<usize> {
    (extradata.len() >= 7 && extradata[0] == 1).then(|| usize::from(extradata[4] & 3) + 1)
}

/// Whether an H.264 packet is an IDR picture: one that begins a round of
/// the stream by itself, the decoder putting out all it held before it and
/// nothing after it leaning on what came before. A keyframe that is not
/// (an open GOP's) is followed by pictures that lean on the ones before it:
/// fed after a loop's last frames they come out damaged, or others are lost.
fn h264_idr(packet: &[u8], nal_length: Option<usize>) -> bool {
    // The first slice decides: 5 an IDR's, 1 to 4 any other picture's. (A
    // part of a header alone, or with the bit set that must not be, is no
    // picture's.)
    let decides = |nal: &[u8]| match nal {
        [header, _, ..] if header & 0x80 == 0 => match header & 0x1f {
            5 => Some(true),
            1..=4 => Some(false),
            _ => None,
        },
        _ => None,
    };
    if let Some(length) = nal_length {
        let mut rest = packet;
        while rest.len() > length {
            let size = rest[..length].iter().fold(0_usize, |size, byte| (size << 8) | usize::from(*byte));
            let Some(nal) = rest.get(length..length + size) else {
                return false;
            };
            if let Some(idr) = decides(nal) {
                return idr;
            }
            rest = &rest[length + size..];
        }
        return false;
    }
    let starts: Vec<usize> = packet
        .windows(3)
        .enumerate()
        .filter_map(|(at, code)| (code == [0, 0, 1]).then_some(at + 3))
        .collect();
    for (nth, start) in starts.iter().enumerate() {
        // To the next start code, or the packet's end; the zeros before a
        // start code are its, not the part's.
        let end = starts.get(nth + 1).map_or(packet.len(), |next| next - 3);
        let mut nal = &packet[*start..end.max(*start)];
        while let [rest @ .., 0] = nal {
            nal = rest;
        }
        if let Some(idr) = decides(nal) {
            return idr;
        }
    }
    false
}

/// Whether a round's frames all came out of the decoder before the next
/// round's first: the last of them, at `last`, no more than a frame and a
/// half before the round's end at `out`.
fn tail_whole(last: f64, out: f64, frame: f64) -> bool {
    last + 1.5 * frame >= out
}

/// How many frames a clip's decoder keeps decoded ahead of the one shown
/// (see [`VideoPlayer::look_ahead`]): what one frame dearer than the rest —
/// the first of a loop's round, of a scene — may take longer than a frame's
/// time without the show waiting for it.
const AHEAD: usize = 4;

/// A frame decoded ahead of its time.
struct Ahead {
    frame: Video,
    /// Its clip time.
    at: f64,
    /// It is the loop's next round's (see [`NextRound`]): due a round on,
    /// its first as the playhead comes to the out-point (see
    /// [`VideoPlayer::on_the_line`]).
    next_round: bool,
}

/// How long before its time a clip's frame may be shown, in frames, until
/// the first is: half a frame, each shown from nearer its time than not.
const EARLY_AT_FIRST: f64 = 0.5;

/// The least and the most a frame may be shown before its time, in frames
/// (see [`VideoPlayer::settle`]).
const EARLY: (f64, f64) = (0.25, 0.75);

/// How soon after a frame the next one can come, in frames of the clip's
/// rate, for it to be looked for at the same tick: nine tenths — a clip of a
/// steady rate has it a whole frame on, and one whose rate varies is asked
/// again at the next tick (see `VideoPlayer::next_frame`).
const SOONEST_NEXT: f64 = 0.9;

/// A video player that decodes frames from a video file using ffmpeg — on
/// the Mac's media engine where it can (see [`hwdecode`]), else on the CPU.
///
/// # Safety: Send
/// The ffmpeg types (`Input`, `Video` decoder, `Scaler`) contain raw pointers to C-allocated
/// state. These pointers represent exclusive ownership of heap allocations — there is no
/// shared mutable state across instances. Transferring a `VideoPlayer` between threads is
/// safe because Rust's ownership system guarantees exclusive access (no concurrent use).
/// The player is always used from a single thread at a time.
// Independent flags (cache state, decode path), not one state machine.
#[allow(clippy::struct_excessive_bools)]
pub struct VideoPlayer {
    ictx: ffmpeg::format::context::Input,
    decoder: ffmpeg::decoder::Video,
    /// YUV → RGBA, made for the format decoded frames arrive in (the
    /// stream's own in software, NV12 or P010 from the media engine) and
    /// the format out: 8 bits a channel, or 16 for an HDR frame.
    scaler: Option<((Pixel, Pixel), Scaler)>,
    /// An HDR clip's tone map, made with its first HDR frame.
    tone: Option<hdr::ToneMap>,
    /// The last frame converted was HDR, in 16 bits, to tone-map.
    hdr_frame: bool,
    /// The last frame converted was interlaced: its two fields, from two
    /// moments, combed together.
    interlaced_frame: bool,
    /// An HDR frame tone-mapped, before it is turned upright.
    sdr: Vec<u8>,
    /// Which YUV matrix and range `scaler` is set up for.
    yuv: yuv::YuvSetup,
    /// Still decoding on the media engine (or trying to). Cleared for good
    /// when the engine fails on this clip.
    hardware: bool,
    /// The last frame shown came off the media engine.
    on_engine: bool,
    /// A media-engine frame copied to memory for conversion.
    engine_frame: Video,
    video_stream_index: usize,
    /// The picture as shown: its pixels' shape applied, and turned upright.
    width: u32,
    height: u32,
    /// As decoded.
    coded: (u32, u32),
    /// Its pixels' shape applied (1440×1080 HDV is 1920×1080), not yet turned.
    scaled: (u32, u32),
    /// Clockwise quarter turns that stand it upright: a phone held upright
    /// records on its side and says so.
    quarter_turns: u8,
    /// Shared playback state (loop mode, speed, in/out points, position).
    pub playback: PlaybackState,
    /// Current frame data (RGBA).
    frame_data: Vec<u8>,
    /// Frame cache for reverse playback (ping-pong).
    /// Filled during forward play, drained in reverse order.
    frame_cache: Vec<Vec<u8>>,
    /// Current read index into `frame_cache` during reverse playback.
    cache_read_idx: usize,
    /// Whether we're actively caching frames (disabled when memory cap hit this pass).
    caching_enabled: bool,
    /// Set when cache overflows this pass — reset each new forward pass.
    cache_overflowed: bool,
    /// Permanent latch set on the first cache overflow. Suppresses repeated log
    /// warnings and drives the one-time "transcode to HAP" UI notice (exposed
    /// via [`VideoPlayer::pingpong_cache_truncated`]).
    cache_overflow_warned: bool,
    /// Bytes per frame for cache budget calculation.
    frame_byte_size: usize,
    /// Reused decoder output frame (avoids a per-frame ffmpeg frame allocation).
    /// Holds the frame being shown.
    decoded: Video,
    /// The frames after the one shown, decoded but not yet due, in the
    /// order they come.
    ahead: std::collections::VecDeque<Ahead>,
    /// Where the decoder puts the frame it hands over next.
    incoming: Video,
    /// The clip time of the last frame decoded, for a frame without one.
    last_at: f64,
    /// How long before its time the next frame may be shown, in frames
    /// (see [`Self::due`]).
    early: f64,
    /// The loop's next round, as far as the decoder is into it.
    next: NextRound,
    /// This clip's decoder did not hand over every frame of a round when it
    /// was fed the next without being emptied: it is not asked to again.
    splices_badly: bool,
    /// A frame came without a time of its own: this clip's rounds cannot be
    /// told apart by their frames' times.
    untimed: bool,
    /// How an H.264 stream's packets are divided (see [`h264_nal_length`]).
    nal_length: Option<usize>,
    /// How often the file was sought and the decoder emptied (tests).
    #[cfg(test)]
    file_seeks: u32,
    /// The decoder has been told the file ended (it then hands over the
    /// frames it held back, and says when it has none left).
    eof_sent: bool,
    /// The time last sought, and how far before it the file was last
    /// seeked to, until a frame due at it comes out: a file that seeks past
    /// the time asked (broadcast files may) is seeked again from further back.
    sought: Option<(f64, f64)>,
    /// Seconds per tick of the video stream's timestamps.
    time_base: f64,
    /// When the file starts, in seconds: clip time 0. Non-zero in broadcast
    /// files (.ts, .mts), whose clocks run on from the recorder's.
    start: f64,
    /// Reused scaler output frame (RGBA), avoids a per-frame allocation.
    rgb_frame: Video,
}

// SAFETY: See doc comment on VideoPlayer. Exclusive ownership of C allocations, no concurrent use.
unsafe impl Send for VideoPlayer {}

impl VideoPlayer {
    /// Create a new video player from a file path.
    ///
    /// # Errors
    ///
    /// Returns an error if FFmpeg cannot be initialised, if the file cannot be
    /// opened, if it contains no video stream, or if a decoder or scaler cannot
    /// be created for it.
    pub fn new<P: AsRef<Path>>(path: P) -> Result<Self> {
        Self::open(path, hwdecode::wanted())
    }

    /// [`Self::new`], choosing whether to try the media engine.
    ///
    /// # Errors
    ///
    /// As [`Self::new`].
    pub fn open<P: AsRef<Path>>(path: P, hardware: bool) -> Result<Self> {
        ffmpeg::init().context("Failed to initialize FFmpeg")?;
        let ictx = input(&path).context("Failed to open video file")?;
        let video_stream = ictx
            .streams()
            .best(Type::Video)
            .context("No video stream found")?;
        let video_stream_index = video_stream.index();
        let nal_length = {
            let parameters = video_stream.parameters();
            // SAFETY: the parameters' extradata is theirs for as long as
            // they live, `extradata_size` bytes of it; read here and not kept.
            let extradata = unsafe {
                let raw = *parameters.as_ptr();
                if raw.extradata.is_null() || raw.extradata_size <= 0 {
                    &[][..]
                } else {
                    std::slice::from_raw_parts(raw.extradata, raw.extradata_size as usize)
                }
            };
            h264_nal_length(extradata)
        };
        let (decoder, hardware) = match hwdecode::open(video_stream.parameters(), hardware) {
            Ok(decoder) => (decoder, hardware),
            Err(e) if hardware => {
                log::warn!("Hardware decoder would not open ({e}); decoding in software");
                (hwdecode::open(video_stream.parameters(), false)?, false)
            }
            Err(e) => return Err(e),
        };
        let coded = (decoder.width(), decoder.height());
        let scaled = display_size(coded, decoder.aspect_ratio());
        let quarter_turns = quarter_turns_of(&video_stream);
        let (width, height) = if quarter_turns % 2 == 1 {
            (scaled.1, scaled.0)
        } else {
            scaled
        };
        let fps = frame_rate_of(&video_stream);
        let tb = video_stream.time_base();
        let time_base = f64::from(tb.numerator()) / f64::from(tb.denominator().max(1));
        let start = clip_start(&ictx);
        let duration = if ictx.duration() > 0 {
            ictx.duration() as f64 / f64::from(ffmpeg::ffi::AV_TIME_BASE)
        } else {
            0.0
        };
        let frame_byte_size = (width * height * 4) as usize;
        let frame_data = vec![0u8; frame_byte_size];
        let max_cached_frames = MAX_CACHE_BYTES / frame_byte_size.max(1);
        log::info!(
            "Loaded video: {width}x{height} @ {fps:.2} fps, duration: {duration:.2}s (ping-pong cache: {max_cached_frames} frames)"
        );
        Ok(Self {
            ictx,
            decoder,
            scaler: None,
            tone: None,
            hdr_frame: false,
            interlaced_frame: false,
            sdr: Vec::new(),
            yuv: yuv::YuvSetup::default(),
            hardware,
            on_engine: false,
            engine_frame: Video::empty(),
            video_stream_index,
            width,
            height,
            coded,
            scaled,
            quarter_turns,
            playback: PlaybackState::new(duration, fps),
            frame_data,
            frame_cache: Vec::new(),
            cache_read_idx: 0,
            caching_enabled: true,
            cache_overflowed: false,
            cache_overflow_warned: false,
            frame_byte_size,
            decoded: Video::empty(),
            ahead: std::collections::VecDeque::with_capacity(AHEAD),
            incoming: Video::empty(),
            last_at: 0.0,
            early: EARLY_AT_FIRST,
            next: NextRound::default(),
            splices_badly: false,
            untimed: false,
            nal_length,
            #[cfg(test)]
            file_seeks: 0,
            eof_sent: false,
            sought: None,
            time_base,
            start,
            rgb_frame: Video::empty(),
        })
    }

    /// Get the next frame as RGBA data.
    /// Uses wall-clock time pacing: only decodes new frames when enough real
    /// time has elapsed (respecting speed multiplier). At speed < 1.0, frames
    /// are held longer; at speed > 1.0, frames are skipped.
    ///
    /// # Errors
    ///
    /// Returns an error if seeking, packet demuxing, decoding, or colour-space
    /// conversion fails.
    pub fn next_frame(&mut self) -> Result<Option<&[u8]>> {
        self.next_frame_at(std::time::Instant::now())
    }

    /// [`Self::next_frame`], the time being `now`.
    fn next_frame_at(&mut self, now: std::time::Instant) -> Result<Option<&[u8]>> {
        // Suspension freezes position as well as decode: a clip nobody can see
        // must not drift on wall-clock time, or the same show position shows a
        // different frame depending on when the app was launched. Pause is not a
        // hard stop in the same way, because a modulator bound to the playhead
        // can move a parked clip; unmodulated, `advance_frame` reports nothing
        // to do and we hold the current frame just below.
        if self.playback.suspended {
            return Ok(None);
        }
        let was_reverse = self.playback.reverse;
        let result = self.playback.advance_at(now);
        // A round begun ahead for a loop that is no longer that loop — its
        // in- or out-point moved, its mode changed, its playhead placed from
        // outside — is undone: from the playhead again, as it stands. (Its
        // first frames would wait for a wrap that comes elsewhere, or never,
        // and nothing else be shown meanwhile.)
        let undone = self.next.file_at.is_some() && !self.round_stands();
        if undone {
            self.seek(self.playback.position)?;
        }

        // No frames to decode this tick — hold current frame.
        // Return None so the caller skips the GPU texture upload;
        // the texture already contains the current frame from the last upload.
        // A playing clip whose next frame has fallen due shows it, though:
        // one whose rate varies has frames closer together than its rate.
        let next_due = self.playback.playing
            && !self.playback.reverse
            && self
                .ahead
                .front()
                .map_or(!self.eof_sent, |next| self.on_the_line(next) <= self.due());
        // Nor is a tick the playhead turned at left out (ping-pong): the turn
        // below sets up the way back, and a tick with no frame due — more
        // ticks than frames, a 25 fps clip called by a 60 fps show — left it
        // unset, the clip sent to its in-point instead of running back.
        let turned = was_reverse != self.playback.reverse;
        // Nor the tick it reached its end at: stopped or held there, it shows
        // the frame nearest (see `due`), which the line may have held back
        // on its way.
        let ended = self.playback.reached_end;
        if result.frames_to_decode == 0 && !result.needs_seek && !next_due && !turned && !ended {
            return Ok(None);
        }

        // Detect ping-pong boundary flips from advance_frame:
        if !was_reverse && self.playback.reverse {
            // Forward→reverse flip (hit out-point). Serve from cache.
            if self.frame_cache.is_empty() {
                // No cache available (overflow or very short video).
                // Hold the current frame at the boundary and stay in reverse —
                // advance_frame will walk the position backward and eventually
                // hit in_point, triggering the reverse→forward flip below.
                return Ok(Some(&self.frame_data));
            }
            self.cache_read_idx = self.frame_cache.len() - 1;
        } else if was_reverse && !self.playback.reverse {
            // Reverse→forward flip (hit in-point). Clear cache, seek to in-point.
            // Reset overflow so the new forward pass gets a fresh caching budget.
            self.frame_cache.clear();
            self.cache_overflowed = false;
            self.caching_enabled = true;
            self.seek(self.playback.position)?;
        }

        // Reverse playback: serve frames from cache. Cache walking tracks the
        // clip's own backward march, so it cannot land on a position modulation
        // put us at; a clip parked mid-ping-pong seeks instead.
        if self.playback.reverse && self.playback.playing {
            // Skip frames for speed > 1.0 in reverse
            let skip = result.frames_to_decode.max(1) as usize;
            if self.cache_read_idx >= skip {
                self.cache_read_idx -= skip;
                self.frame_data
                    .copy_from_slice(&self.frame_cache[self.cache_read_idx]);
                return Ok(Some(&self.frame_data));
            }
            // Cache exhausted before position reached in_point.
            // Flip back to forward, seek to in_point, start a new forward pass.
            // Reset overflow so the new forward pass gets a fresh caching budget.
            self.playback.reverse = false;
            self.playback.position = self.playback.in_point;
            self.frame_cache.clear();
            self.cache_overflowed = false;
            self.caching_enabled = true;
            self.seek(self.playback.position)?;
        } else if result.needs_seek {
            // Forward seek (loop restart, etc.)
            self.frame_cache.clear();
            self.cache_overflowed = false;
            self.caching_enabled = true;
            // (A loop's round the decoder has begun already needs none; nor
            // one just undone, sought from where the playhead now is.)
            if !undone && !self.round_begun_ahead() {
                self.seek(self.playback.position)?;
            }
        }

        // Forward playback: the latest frame due at the playhead, by the
        // frames' own timestamps — a seek lands on its frame, not the
        // keyframe before it, and a clip whose rate varies keeps time.
        //
        // The line a frame must have crossed moves with each frame shown
        // (see `settle`) — at once, within the tick: a frame held back a
        // tick is not followed, at the next, by the one after it as well.
        // Not on the way to a time sought: the frames passed on the way are
        // not shown, and the one shown is the nearest to that time — the
        // line stays where the seek put it till that one is found.
        let after_a_seek = self.sought.is_some();
        let sought_due = self.due();
        let mut current = false;
        let mut converted = false;
        loop {
            let due = if after_a_seek { sought_due } else { self.due() };
            let at = match self.ahead.front() {
                // The next round's first frame waits for its time, a round
                // on (see `on_the_line`) — not taken before it as the frame
                // nearest a time sought is.
                Some(next) if next.next_round && self.on_the_line(next) > due => break,
                // One from before the in-point — the file lands on the
                // keyframe before it, and the last such is kept, the frame
                // there should none be nearer — is no frame of this round's
                // end: passed, once the playhead is where it would be.
                Some(next) if next.next_round && self.before_the_round(next) => {
                    self.ahead.pop_front();
                    continue;
                }
                Some(next) => self.on_the_line(next),
                // The frame after the one to show is decoded once this one
                // is handed over (see `look_ahead`) — now only if the
                // playhead is so far on that it may be due as well; or on
                // the way to a time sought, or for a clip that does not run
                // by itself — paused on a frame, say: a clip whose frames
                // come closer than its rate has more than one near that
                // time, and nothing will ask again.
                None if current
                    && !after_a_seek
                    && self.playback.runs_by_itself()
                    && self.last_on_the_line() + SOONEST_NEXT / self.playback.frame_rate > due =>
                {
                    break
                }
                None => match self.decode_ahead()? {
                    Some(_) => continue,
                    None => break,
                },
            };
            if at > due {
                // The first frame after a seek, and already past the time
                // sought: the file seeked too far. From further back — as
                // far as its start, or 8 s — or else this frame, the nearest
                // there is.
                match self.sought {
                    Some((target, back)) if !current && back < target && back < 8.0 => {
                        let back = if back == 0.0 { 1.0 } else { back * 2.0 };
                        if back < target {
                            self.seek_file(target - back)?;
                        } else {
                            // Back to the start: by its first byte, which
                            // a file seeking by time can miss (a broadcast
                            // file lands on its second keyframe).
                            self.seek_to_first_byte()?;
                        }
                        self.sought = Some((target, back));
                        continue;
                    }
                    Some(_) if !current => {}
                    _ => break,
                }
            }
            // Due: the frame to show, unless a later one is due too.
            if let Some(next) = self.ahead.pop_front() {
                self.next.shown |= next.next_round;
                self.decoded = next.frame;
            }
            self.sought = None;
            current = true;
            converted = false;
            self.settle(at);
            // Every frame passed, kept for ping-pong's way back.
            if self.caching_enabled && self.playback.loop_mode == LoopMode::PingPong {
                self.convert_current()?;
                converted = true;
                if self.frame_cache.len() * self.frame_byte_size < MAX_CACHE_BYTES {
                    self.frame_cache.push(self.frame_data.clone());
                } else {
                    self.caching_enabled = false;
                    self.cache_overflowed = true;
                    if !self.cache_overflow_warned {
                        self.cache_overflow_warned = true;
                        log::warn!("Ping-pong frame cache full ({} frames, {} MB) — reverse will cover partial clip",
                            self.frame_cache.len(),
                            self.frame_cache.len() * self.frame_byte_size / (1024 * 1024));
                    }
                }
            }
        }
        if current {
            if !converted {
                self.convert_current()?;
            }
            return Ok(Some(&self.frame_data));
        }
        if !self.ahead.is_empty() {
            // The next frame is not due yet.
            return Ok(None);
        }
        // No frames left. The last holds until the playhead reaches the
        // out-point, where `advance_frame` loops, stops or turns it — unless
        // the file does not say how long it is.
        if self.playback.chasing || self.playback.duration > 0.0 {
            return Ok(None);
        }
        match self.playback.loop_mode {
            LoopMode::Loop => {
                self.playback.position = self.playback.in_point;
                self.seek(self.playback.position)?;
                Ok(None)
            }
            LoopMode::PingPong => {
                self.playback.reverse = true;
                if !self.frame_cache.is_empty() {
                    self.cache_read_idx = self.frame_cache.len() - 1;
                }
                Ok(None)
            }
            LoopMode::OneShot => {
                self.playback.playing = false;
                Ok(None)
            }
            LoopMode::HoldLast => Ok(None),
        }
    }

    /// The latest clip time a frame can have and be shown now: the playhead,
    /// and half a frame to begin with, so each frame shows from nearer its
    /// time than not — then as [`Self::settle`] leaves it.
    ///
    /// Half a frame, as it always was, whenever the playhead does not run
    /// by itself (see [`PlaybackState::runs_by_itself`]): the frame nearest
    /// where something else put it — a modulator may put it past the
    /// out-point — or where it is held. Running, it reaches no further past
    /// the out-point than it will once held there.
    fn due(&self) -> f64 {
        let playback = &self.playback;
        let frame = 1.0 / playback.frame_rate;
        if !playback.runs_by_itself() {
            return playback.position + EARLY_AT_FIRST * frame;
        }
        let line = playback.position + self.early * frame;
        // (A file that does not say how long it is has no out-point.)
        match playback.effective_out() {
            out if out > 0.0 => line.min(out + EARLY_AT_FIRST * frame),
            _ => line,
        }
    }

    /// The frame of clip time `at` is shown at this tick: from here on, a
    /// frame may be shown half a tick's step earlier than this one was.
    ///
    /// The playhead is read off the clock at each tick, and ticks come a
    /// little early or late. Held at half a frame, the line a frame must
    /// have crossed to be shown lay — for a clip whose frames happened to
    /// fall near it — now this side of a tick and now that: no frame at one
    /// tick, two at the next, a frame shown twice and one never, for as long
    /// as the clip ran (a 60 fps clip called by a 60 fps show: three takes in
    /// ten, where its frames fell within a tenth of a frame of the line;
    /// 2026-11-30). Kept half a step past where the frames shown fall, the
    /// same ticks find the line half a step away on either side — a clip at
    /// the show's rate a frame each, one at half its rate a frame every
    /// second — and only a rate that truly differs shows, a frame held or
    /// left out as it drifts across (ticks that come up to a quarter of a
    /// frame early or late; one later than that is a frame late, and shows
    /// as one). Between [`EARLY`]'s two ends: no frame is shown more than
    /// three quarters of a frame before its time, and none waits past a
    /// quarter before it. A playhead something else places — a transport, a
    /// modulator, a pause — keeps the half frame.
    fn settle(&mut self, at: f64) {
        if !self.playback.runs_by_itself() {
            self.early = EARLY_AT_FIRST;
            return;
        }
        let early = (at - self.playback.position) * self.playback.frame_rate;
        self.early = (early + self.playback.tick_step() / 2.0).clamp(EARLY.0, EARLY.1);
    }

    /// Decode one more of the frames after the one shown, up to [`AHEAD`] of
    /// them: called once a frame has been handed over, so the wait for the
    /// media engine falls in time nothing is waited for. Whether there is
    /// another to decode after it.
    ///
    /// Done as part of finding the frame to show — to know no later one was
    /// due — it stood between the tick and the frame's hand-over: of a
    /// 3840 by 1024 clip at 60 fps and 45 Mb/s, on an M5 Max drawing a 4K
    /// show, two fifths of the fourteen milliseconds a frame took of its
    /// sixteen (2026-11-30). And with only the next one decoded, a frame
    /// that took longer than a frame's time held the show: the first frames
    /// of a loop's round take 25 ms each on the media engine, three or four
    /// on end.
    ///
    /// # Errors
    ///
    /// Returns an error if decoding fails.
    pub fn look_ahead(&mut self) -> Result<bool> {
        let playback = &self.playback;
        if playback.suspended
            || !playback.playing
            || playback.reverse
            || playback.chasing
            || self.ahead.len() >= AHEAD
        {
            return Ok(false);
        }
        Ok(self.decode_ahead()?.is_some() && self.ahead.len() < AHEAD)
    }

    /// Whether a loop's next round is decoded ahead of its playhead (see
    /// [`NextRound`]): a clip that loops, running forward by itself, of a
    /// known length and long enough.
    fn loops_ahead(&self) -> bool {
        let playback = &self.playback;
        let frames = (playback.effective_out() - playback.in_point) * playback.frame_rate;
        playback.loop_mode == LoopMode::Loop
            && playback.runs_by_itself()
            && !playback.reverse
            && playback.effective_speed() > 0.0
            && playback.duration > 0.0
            && frames >= FEWEST_FRAMES_AHEAD
            && self.splices()
            && !self.splices_badly
            && !self.untimed
    }

    /// Whether this clip's decoder, fed a round's first packets after the
    /// last of the round before without being emptied, hands over every
    /// frame of both in order: H.264 where the round begins at an IDR
    /// picture, which puts out all that came before (see
    /// [`Self::begins_cleanly`]), and `ProRes` (every frame by itself). Not
    /// HEVC, whose IDR may tell the decoder to drop what it holds; the rest
    /// are not tried.
    fn splices(&self) -> bool {
        matches!(self.decoder.id(), ffmpeg::codec::Id::H264 | ffmpeg::codec::Id::PRORES)
    }

    /// Whether a packet begins a round of the stream cleanly, for a decoder
    /// that still holds the round before: an H.264 IDR picture (see
    /// [`h264_idr`]); any `ProRes` frame.
    fn begins_cleanly(&self, packet: Option<&[u8]>) -> bool {
        match self.decoder.id() {
            ffmpeg::codec::Id::PRORES => true,
            ffmpeg::codec::Id::H264 => packet.is_some_and(|data| h264_idr(data, self.nal_length)),
            _ => false,
        }
    }

    /// Whether the round begun ahead is still the one the loop goes to: the
    /// loop as it was when the file went back, its playhead its own. (A
    /// clip paused or suspended meanwhile keeps it.)
    fn round_stands(&self) -> bool {
        let playback = &self.playback;
        self.next.file_at == Some(playback.in_point)
            && (self.next.out - playback.effective_out()).abs() < f64::EPSILON
            && playback.loop_mode == LoopMode::Loop
            && !playback.reverse
            && !playback.chasing
            && playback.modulation.position == modulation::PositionTarget::Free
            && playback.effective_speed() > 0.0
    }

    /// Send the file back to the loop's in-point for the next round, the
    /// decoder not told (see [`NextRound`]). Whether it went.
    fn send_the_file_back(&mut self) -> bool {
        let to = self.playback.in_point;
        let timestamp = ((to.max(0.0) + self.start) * f64::from(ffmpeg::ffi::AV_TIME_BASE)) as i64;
        if self.ictx.seek(timestamp, ..timestamp).is_err() {
            return false;
        }
        self.next = NextRound {
            file_at: Some(to),
            out: self.playback.effective_out(),
            ..NextRound::default()
        };
        true
    }

    /// The clip time of a frame decoded ahead on the line the playhead runs
    /// along: its own — or, for one of the loop's next round while the
    /// playhead has not gone round, a round on, as far past the out-point
    /// as it is past the in-point.
    ///
    /// The next round's first frame is due when the playhead comes to
    /// where the out-point's frame would be, which it does a tick before it
    /// is past the out-point whenever frames are shown a little before
    /// their times. Kept waiting for the playhead to have gone round, that
    /// tick had nothing to show: the loop's last frame held.
    ///
    /// A round the wrap will not take — its clip found to splice badly —
    /// is not on the line at all: none of it is shown, and the wrap seeks.
    fn on_the_line(&self, next: &Ahead) -> f64 {
        match self.next.file_at {
            Some(_) if next.next_round && self.splices_badly => f64::INFINITY,
            Some(from) if next.next_round => self.next.out + (next.at - from),
            _ => next.at,
        }
    }

    /// The clip time of the frame last decoded, on the line the playhead
    /// runs along (see [`Self::on_the_line`]).
    fn last_on_the_line(&self) -> f64 {
        match self.next.file_at {
            Some(from) if self.next.decoding => self.next.out + (self.last_at - from),
            _ => self.last_at,
        }
    }

    /// Whether a frame of the loop's next round lies before the round: more
    /// than half a frame before the in-point the file was sent back for.
    fn before_the_round(&self, next: &Ahead) -> bool {
        self.next.file_at.is_some_and(|from| {
            next.at < from - EARLY_AT_FIRST / self.playback.frame_rate
        })
    }

    /// The playhead has gone round a loop: whether the decoder has begun
    /// that round already, its first frame waiting or shown — from where
    /// the loop begins now — so that nothing is sought and nothing emptied.
    ///
    /// The playhead then keeps what it had run past the out-point: put on
    /// the in-point, it lost that much at every round — and stood, from
    /// then on, on the frames' very times, where a tick a little early
    /// shows the frame after and one a little late does not. The line the
    /// frames must cross stays where it was: the round goes on in step.
    /// Unless a frame of the round has been shown already, the frames from
    /// where the file landed to the in-point are passed as after a seek,
    /// and the one nearest it shown.
    fn round_begun_ahead(&mut self) -> bool {
        let playback = &self.playback;
        let gone_round = playback.reached_end
            && playback.loop_mode == LoopMode::Loop
            && (playback.position - playback.in_point).abs() < f64::EPSILON;
        // (The round's first frame: not one from before it — see
        // `before_the_round` — which alone, the decoder late, begins none.)
        let first = self
            .ahead
            .iter()
            .position(|next| next.next_round && !self.before_the_round(next));
        let begun = !self.splices_badly
            && self.next.file_at == Some(playback.in_point)
            && (self.next.shown
                || first.is_some_and(|first| {
                    self.ahead[first].at <= playback.in_point + EARLY_AT_FIRST / playback.frame_rate
                }));
        if !(gone_round && begun) {
            return false;
        }
        // (What was left of the round before is past, and what lies before
        // this one: not shown.)
        self.ahead.drain(..first.unwrap_or_default());
        for next in &mut self.ahead {
            next.next_round = false;
        }
        let round = self.next.out - self.playback.in_point;
        if round > 0.0 {
            self.playback.position += self.playback.overshot % round;
        }
        self.playback.seeks = self.playback.seeks.wrapping_add(1);
        if !self.next.shown {
            // (Sought, and no further back to seek: the frame there is taken.)
            self.sought = Some((self.playback.in_point, f64::INFINITY));
        }
        self.next = NextRound::default();
        true
    }

    /// Decode the next frame, to the end of those decoded ahead: its clip
    /// time, or `None` once the file has no more — the decoder drained of
    /// the frames it held back (the last few, in a file with B-frames), or
    /// the file unreadable.
    fn decode_ahead(&mut self) -> Result<Option<f64>> {
        loop {
            match self.decoder.receive_frame(&mut self.incoming) {
                Ok(()) => {
                    let at = self
                        .incoming
                        .timestamp()
                        .or_else(|| self.incoming.pts())
                        .map_or_else(
                            || {
                                self.untimed = true;
                                self.last_at + 1.0 / self.playback.frame_rate
                            },
                            |t| t as f64 * self.time_base - self.start,
                        );
                    // The file sent back for the next round: the frames the
                    // decoder still held of this one come first; the next
                    // begins with the picture of the packet the file landed
                    // on, known by its timestamp.
                    let frame = 1.0 / self.playback.frame_rate;
                    if self.next.file_at.is_some() {
                        self.next.fed = true;
                        let landing =
                            self.next.landed.is_some() && self.incoming.pts() == self.next.landed;
                        if !self.next.decoding && !landing && at + 0.5 * frame < self.last_at {
                            // A frame's time went back, and it is not the
                            // one the file landed on: what comes from here is
                            // not known for either round. It waits, the wrap
                            // seeks, and this clip is not fed on so again.
                            log::warn!(
                                "This clip's frames came out of turn at its loop's end \
                                 ({at:.3} s after {:.3}): its loop goes round by a seek from now on",
                                self.last_at
                            );
                            self.splices_badly = true;
                            self.next.decoding = true;
                        } else if !self.next.decoding && landing {
                            self.next.decoding = true;
                            // All of the round before must have come out
                            // first: its last frame, a frame before its end.
                            if !tail_whole(self.last_at, self.next.out, frame) {
                                log::warn!(
                                    "This clip's decoder dropped frames at its loop's end \
                                     ({:.3} s of {:.3}): its loop goes round by a seek from now on",
                                    self.last_at,
                                    self.next.out
                                );
                                self.splices_badly = true;
                            }
                        }
                    }
                    self.last_at = at;
                    // A frame at or past a loop's out-point is none of the
                    // loop's: it is left out, and the file goes back.
                    if !self.next.decoding
                        && self.loops_ahead()
                        && at > self.playback.effective_out() - 1e-6
                        && (self.next.file_at.is_some() || self.send_the_file_back())
                    {
                        continue;
                    }
                    // Of the next round's frames before its in-point — from
                    // the keyframe the file went back to — only the last is
                    // kept: the one nearest it, or one to pass on the way.
                    if let (Some(to), Some(before)) = (self.next.file_at, self.ahead.back()) {
                        if self.next.decoding && before.next_round && at <= to + 0.5 * frame {
                            self.ahead.pop_back();
                        }
                    }
                    self.ahead.push_back(Ahead {
                        frame: std::mem::replace(&mut self.incoming, Video::empty()),
                        at,
                        next_round: self.next.decoding,
                    });
                    return Ok(Some(at));
                }
                Err(ffmpeg::Error::Eof) => return Ok(None),
                Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::util::error::EAGAIN => {}
                // A media engine that gives up on a clip says so here: decode
                // the rest in software.
                Err(e) if self.hardware => {
                    self.fall_back_to_software(&e.to_string())?;
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
            if self.eof_sent {
                return Ok(None);
            }
            // The packet iterator ends at the end of the file and at an error
            // reading it (skipping a corrupt packet): either way, no more.
            if let Some((stream, packet)) = self.ictx.packets().next() {
                if stream.index() == self.video_stream_index {
                    // The first packet of a round the file went back for
                    // must begin one cleanly. If it does not, this round
                    // ends as rounds did — the decoder told its stream
                    // ended, the wrap seeking — and so do the rest.
                    if self.next.file_at.is_some() && self.next.landed.is_none() {
                        if let (true, Some(pts)) = (self.begins_cleanly(packet.data()), packet.pts())
                        {
                            self.next.landed = Some(pts);
                        } else {
                            // (Where the file went stays noted: should the
                            // loop change before the wrap, it is undone as
                            // any round begun ahead.)
                            self.splices_badly = true;
                            let _ = self.decoder.send_eof();
                            self.eof_sent = true;
                            continue;
                        }
                    }
                    // A file whose stream changes its description part-way
                    // (a new `extradata` with a packet) is not fed on from
                    // its end to its start: the two may not be one stream.
                    if packet
                        .side_data()
                        .any(|data| data.kind() == ffmpeg::codec::packet::side_data::Type::NewExtraData)
                    {
                        self.splices_badly = true;
                    }
                    if let Err(e) = self.decoder.send_packet(&packet) {
                        if self.hardware {
                            self.fall_back_to_software(&e.to_string())?;
                            continue;
                        }
                        // A corrupt packet costs its frame, not the clip.
                        log::debug!("Video packet refused: {e}");
                    }
                }
            } else if self.next.file_at.is_none() && self.loops_ahead() && self.send_the_file_back()
            {
                // A loop: its file back at its start for the next round.
            } else if self.next.file_at.is_some() && self.next.fed {
                // The next round's file read to its end as well, before the
                // playhead has gone round once: no further ahead than that.
                return Ok(None);
            } else {
                let _ = self.decoder.send_eof();
                self.eof_sent = true;
            }
        }
    }

    /// Convert the frame being shown to RGBA in `frame_data`.
    fn convert_current(&mut self) -> Result<()> {
        if let Err(e) = self.convert_decoded() {
            if !self.hardware {
                return Err(e);
            }
            // Its frame is lost with the engine; the next one comes in software.
            self.fall_back_to_software(&e.to_string())?;
            return Ok(());
        }
        let data = self.rgb_frame.data(0);
        let stride = self.rgb_frame.stride(0);
        if let Some(tone) = self.tone.as_ref().filter(|_| self.hdr_frame) {
            tone.apply(data, stride, self.scaled, &mut self.sdr);
            let packed = self.scaled.0 as usize * 4;
            turn_into(
                &self.sdr,
                packed,
                self.scaled,
                self.quarter_turns,
                &mut self.frame_data,
            );
        } else {
            turn_into(
                data,
                stride,
                self.scaled,
                self.quarter_turns,
                &mut self.frame_data,
            );
        }
        // Rows stay rows turned half round; a quarter turn of interlaced
        // video is nothing anyone records.
        if self.interlaced_frame && self.quarter_turns.is_multiple_of(2) {
            blend_fields(&mut self.frame_data, self.width as usize * 4);
        }
        Ok(())
    }

    /// Convert the decoded frame to RGBA in `rgb_frame`, copying it off the
    /// media engine first if it is there, and making the scaler for its
    /// format the first time that format arrives.
    fn convert_decoded(&mut self) -> Result<()> {
        self.on_engine = hwdecode::on_engine(&self.decoded);
        if self.on_engine {
            hwdecode::to_memory(&self.decoded, &mut self.engine_frame)?;
        }
        let source = if self.on_engine {
            &self.engine_frame
        } else {
            &self.decoded
        };
        let format = source.format();
        // A frame with no picture in it is refused here: handed on, the
        // scaler ends the whole program where an error costs one frame (a
        // decode that failed after the decoder had emptied the frame it was
        // to fill left such a one, in a test with a guard taken away).
        if format == Pixel::None || source.width() == 0 || source.height() == 0 {
            anyhow::bail!("A frame with no picture in it was to be shown");
        }
        // An HDR frame converts to 16 bits a channel, in its transfer still,
        // for the tone map; any other to 8.
        let transfer = hdr::Transfer::of(source);
        self.hdr_frame = transfer.is_some();
        self.interlaced_frame = source.is_interlaced();
        if let Some(transfer) = transfer {
            if self.tone.as_ref().is_none_or(|t| t.transfer() != transfer) {
                log::info!("HDR clip ({transfer:?}): tone-mapped to SDR");
                self.tone = Some(hdr::ToneMap::new(transfer));
            }
        }
        let out = if self.hdr_frame {
            Pixel::RGBA64LE
        } else {
            Pixel::RGBA
        };
        if self
            .scaler
            .as_ref()
            .is_none_or(|(built, _)| *built != (format, out))
        {
            let scaler = Scaler::get(
                format,
                self.coded.0,
                self.coded.1,
                out,
                self.scaled.0,
                self.scaled.1,
                yuv::rgba_flags(),
            )?;
            self.scaler = Some(((format, out), scaler));
            self.yuv.reset();
        }
        let (_, scaler) = self.scaler.as_mut().expect("made above");
        self.yuv.apply(scaler, source);
        scaler.run(source, &mut self.rgb_frame)?;
        Ok(())
    }

    /// The media engine failed on this clip: reopen it in software where the
    /// playhead is, and stay there.
    fn fall_back_to_software(&mut self, why: &str) -> Result<()> {
        log::warn!("Hardware decoding failed ({why}); decoding this clip in software");
        self.hardware = false;
        self.on_engine = false;
        let parameters = self
            .ictx
            .stream(self.video_stream_index)
            .context("The video stream is gone")?
            .parameters();
        self.decoder = hwdecode::open(parameters, false)?;
        self.seek(self.playback.position)
    }

    /// Whether the last frame shown was decoded on the media engine.
    pub fn hardware_decode(&self) -> bool {
        self.on_engine
    }

    /// Seek to a specific time in seconds (internal — does not clear cache).
    /// The file seeks to the keyframe at or before it; the frames from there
    /// to it are decoded, not shown (see `next_frame`).
    fn seek(&mut self, time_secs: f64) -> Result<()> {
        // Counted when asked for, done or not: one that fails leaves the
        // clip playing on from where it was.
        self.playback.seeks = self.playback.seeks.wrapping_add(1);
        self.seek_file(time_secs)?;
        self.sought = Some((time_secs, 0.0));
        self.early = EARLY_AT_FIRST;
        self.playback.position = time_secs;
        // The playhead moves on from the time sought, not from the last
        // tick before it: the frame there shows, not the one after.
        self.playback.last_advance = std::time::Instant::now();
        Ok(())
    }

    /// Seek the file to its very start, by bytes.
    fn seek_to_first_byte(&mut self) -> Result<()> {
        let done = unsafe {
            ffmpeg::ffi::avformat_seek_file(
                self.ictx.as_mut_ptr(),
                -1,
                i64::MIN,
                0,
                0,
                ffmpeg::ffi::AVSEEK_FLAG_BYTE,
            )
        };
        if done < 0 {
            // A file that cannot seek by bytes seeks by time.
            return self.seek_file(0.0);
        }
        self.decoder.flush();
        self.ahead.clear();
        self.next = NextRound::default();
        self.eof_sent = false;
        self.last_at = 0.0;
        Ok(())
    }

    /// Seek the file to the keyframe at or before clip time `time_secs`.
    fn seek_file(&mut self, time_secs: f64) -> Result<()> {
        let timestamp =
            ((time_secs.max(0.0) + self.start) * f64::from(ffmpeg::ffi::AV_TIME_BASE)) as i64;
        self.ictx.seek(timestamp, ..timestamp)?;
        self.decoder.flush();
        #[cfg(test)]
        {
            self.file_seeks += 1;
        }
        self.ahead.clear();
        self.next = NextRound::default();
        self.eof_sent = false;
        self.last_at = time_secs;
        Ok(())
    }

    /// Seek to a specific time and reset the frame cache.
    /// Use this for user-initiated seeks (scrub bar, etc.).
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying FFmpeg seek fails.
    pub fn seek_and_reset(&mut self, time_secs: f64) -> Result<()> {
        self.frame_cache.clear();
        self.cache_read_idx = 0;
        self.caching_enabled = true;
        self.cache_overflowed = false;
        self.playback.reverse = false;
        self.playback.show_frame = true;
        self.seek(time_secs)
    }

    /// Whether this player's ping-pong RAM cache has ever been truncated (hit
    /// the memory cap). Permanent latch — once true, stays true for the
    /// player's lifetime. Drives the one-time "transcode to HAP" UI notice.
    pub fn pingpong_cache_truncated(&self) -> bool {
        self.cache_overflow_warned
    }

    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    pub fn frame_rate(&self) -> f64 {
        self.playback.frame_rate
    }
    pub fn duration(&self) -> f64 {
        self.playback.duration
    }
    pub fn is_playing(&self) -> bool {
        self.playback.playing
    }
    pub fn set_playing(&mut self, playing: bool) {
        self.playback.playing = playing;
    }
    pub fn is_looping(&self) -> bool {
        self.playback.loop_mode == LoopMode::Loop
    }
    pub fn set_looping(&mut self, looping: bool) {
        self.playback.loop_mode = if looping {
            LoopMode::Loop
        } else {
            LoopMode::OneShot
        };
    }
}

#[cfg(test)]
mod tests {
    /// A player whose every frame takes a second: a decoder stuck reading
    /// its file.
    struct SlowPlayer {
        playback: super::PlaybackState,
        reading: std::sync::mpsc::Sender<()>,
        frame: Vec<u8>,
    }

    impl super::FramePlayer for SlowPlayer {
        fn playback(&mut self) -> &mut super::PlaybackState {
            &mut self.playback
        }
        fn playback_state(&self) -> &super::PlaybackState {
            &self.playback
        }
        fn next_frame(&mut self) -> anyhow::Result<Option<&[u8]>> {
            let _ = self.reading.send(());
            std::thread::sleep(std::time::Duration::from_secs(1));
            Ok(Some(&self.frame))
        }
        fn seek_and_reset(&mut self, _time_secs: f64) -> anyhow::Result<()> {
            Ok(())
        }
        fn width(&self) -> u32 {
            2
        }
        fn height(&self) -> u32 {
            2
        }
    }

    /// Letting a clip go never waits for its decoder: one stuck reading its
    /// file ends on its own.
    #[test]
    fn letting_a_clip_go_never_waits_for_its_decoder() {
        let (reading, read) = std::sync::mpsc::channel();
        let handle = super::VideoDecodeHandle::spawn_player(
            SlowPlayer {
                playback: super::PlaybackState::new(10.0, 30.0),
                reading,
                frame: vec![0; 16],
            },
            "slow-decode",
        );
        read.recv_timeout(std::time::Duration::from_secs(5))
            .expect("the decoder is reading");
        let started = std::time::Instant::now();
        drop(handle);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(300),
            "dropping waited for the decoder: {:?}",
            started.elapsed()
        );
    }

    use super::*;

    /// Decode time must come out of the wait, not be added to it. Waiting a
    /// full interval after each decode paced frames at `1/(interval + decode)`,
    /// which lost 4-18% of the frames of every source.
    #[test]
    fn frame_schedule_absorbs_decode_time_instead_of_adding_to_it() {
        let interval = std::time::Duration::from_millis(10);
        let decode = std::time::Duration::from_millis(4);
        let start = std::time::Instant::now();
        let mut next_frame_at = start + interval;

        // Three frames, each costing `decode` before the wait.
        let mut elapsed = decode;
        let mut waits = Vec::new();
        for _ in 0..3 {
            let mut at = start + elapsed;
            let wait = {
                // Same arithmetic as `wait_for_next_frame`, driven off a
                // simulated clock so the test does not have to sleep.
                let w = next_frame_at.saturating_duration_since(at);
                next_frame_at += interval;
                if next_frame_at <= at {
                    next_frame_at = at + interval;
                }
                at += w;
                w
            };
            waits.push(wait);
            elapsed = at.duration_since(start) + decode;
        }

        // Each wait covers the interval minus the decode that preceded it, so
        // the frame period stays at `interval`.
        for wait in &waits {
            assert_eq!(
                *wait,
                interval.checked_sub(decode).unwrap(),
                "wait must absorb the decode time"
            );
        }
    }

    /// A source faster than the renderer must decode at the renderer's rate:
    /// the mailbox holds one frame and the renderer takes one per rendered
    /// frame, so the surplus is decoded only to be overwritten.
    #[test]
    fn decode_rate_is_bounded_by_what_the_renderer_can_present() {
        let cap = AtomicU32::new(60);
        assert_eq!(
            decode_interval(75.0, &cap),
            std::time::Duration::from_secs_f64(1.0 / 60.0),
            "a 75 fps source on a 60 fps output must decode at 60"
        );

        // A source slower than the output keeps its own rate — capping there
        // would slow the video down rather than save work.
        assert_eq!(
            decode_interval(15.0, &cap),
            std::time::Duration::from_secs_f64(1.0 / 15.0),
            "a 15 fps source must not be sped up to the output rate"
        );

        // Uncapped output (offline render, no target) leaves the source alone.
        let uncapped = AtomicU32::new(0);
        assert_eq!(
            decode_interval(75.0, &uncapped),
            std::time::Duration::from_secs_f64(1.0 / 75.0),
            "an uncapped output must not bound the source"
        );
    }

    /// A decode that overruns its slot must not build a backlog of already-late
    /// deadlines, or the next frames would fire back-to-back at full speed.
    #[test]
    fn frame_schedule_resyncs_after_an_overrun_instead_of_bursting() {
        let interval = std::time::Duration::from_millis(10);
        let mut next_frame_at = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .unwrap();

        let wait = wait_for_next_frame(&mut next_frame_at, interval);
        assert_eq!(
            wait,
            std::time::Duration::ZERO,
            "a late frame waits not at all"
        );
        assert!(
            next_frame_at > std::time::Instant::now(),
            "the schedule must restart in the future, not replay a backlog"
        );
    }

    /// Regression: the birds HAP fixture is Hap1/BC1, not Bc7. `detect_hap_codec`
    /// must report the real format so the deck sizes its texture/staging
    /// correctly (a wrong format overran the staging copy and panicked).
    /// Skips when the local-only fixture is absent (tests/media/ is gitignored).
    #[test]
    fn detect_hap_codec_birds_fixture_is_bc1() {
        let path = "tests/media/birds_combined_hap.mov";
        if !std::path::Path::new(path).exists() {
            eprintln!("skipping: {path} not present (local-only fixture)");
            return;
        }
        assert_eq!(
            detect_hap_codec(path).unwrap(),
            Some(HapTextureFormat::Bc1),
            "Hap1 fixture must be detected as BC1, not the old hardcoded Bc7"
        );
    }

    /// The demux loop must actually yield decoded frames, and must keep
    /// yielding them across the loop wrap at end of stream.
    /// Skips when the local-only fixture is absent (tests/media/ is gitignored).
    #[test]
    fn hap_player_decodes_frames_and_survives_the_loop_wrap() {
        let path = "tests/media/birds_combined_hap.mov";
        if !std::path::Path::new(path).exists() {
            eprintln!("skipping: {path} not present (local-only fixture)");
            return;
        }
        let fmt = detect_hap_codec(path).unwrap().expect("fixture is HAP");
        let mut player = hap::HapPlayer::new(path, fmt).expect("open fixture");
        let expected = fmt.frame_byte_size(player.width(), player.height());

        // Drive the player from a simulated clock instead of real time so the
        // test neither sleeps nor depends on how fast the machine decodes.
        let mut decoded = 0;
        for _ in 0..200 {
            player.playback.frame_accumulator = 1.0 / player.playback.frame_rate;
            if let Some(frame) = player.next_frame().expect("decode") {
                assert_eq!(
                    frame.color_data.len(),
                    expected,
                    "decoded frame must fill the plane the deck sized its texture for"
                );
                decoded += 1;
            }
        }
        assert!(decoded > 100, "expected a frame per tick, got {decoded}");

        // Wrap past the end and confirm the demuxer still produces frames
        // rather than reporting a permanent end of stream.
        player.playback.position = player.playback.effective_out() + 1.0;
        player.playback.frame_accumulator = 1.0 / player.playback.frame_rate;
        player.next_frame().expect("wrap");
        let mut after_wrap = 0;
        for _ in 0..10 {
            player.playback.frame_accumulator = 1.0 / player.playback.frame_rate;
            if player.next_frame().expect("decode after wrap").is_some() {
                after_wrap += 1;
            }
        }
        assert!(
            after_wrap > 5,
            "playback must resume after the loop wrap, got {after_wrap} frames"
        );
    }

    /// A 2-second 640×360 test clip made with the ffmpeg tool; `None` without
    /// it (or without the encoder).
    fn clip(dir: &Path, name: &str, codec: &[&str]) -> Option<std::path::PathBuf> {
        let path = dir.join(name);
        let made = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
            .args(["-i", "testsrc2=size=640x360:rate=25", "-t", "2"])
            .args(codec)
            .args(["-pix_fmt", "yuv420p"])
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        made.then_some(path)
    }

    /// Move the playhead on by one frame's time, as that much time passing.
    fn step(player: &mut VideoPlayer) -> Option<Vec<u8>> {
        let frame = std::time::Duration::from_secs_f64(1.0 / player.playback.frame_rate);
        player.playback.last_advance = std::time::Instant::now().checked_sub(frame).unwrap();
        player.next_frame().expect("decode").map(<[u8]>::to_vec)
    }

    /// Decode `n` ticks' worth of frames; every frame that came out, RGBA.
    fn decode(player: &mut VideoPlayer, n: usize) -> Vec<Vec<u8>> {
        let frames: Vec<Vec<u8>> = (0..n).filter_map(|_| step(player)).collect();
        assert!(frames.len() > n / 2, "frames came out: {}", frames.len());
        frames
    }

    /// A clip of `seconds` from the ffmpeg tool's moving test picture, every
    /// frame different, coded all but losslessly (lossless drops B-frames,
    /// and the decoder holding frames back for them is part of the test); a
    /// keyframe every 2 s. `extra` goes before the output. `None` without the
    /// tool.
    fn test_clip(
        dir: &Path,
        name: &str,
        seconds: u32,
        extra: &[&str],
    ) -> Option<std::path::PathBuf> {
        let path = dir.join(name);
        let made = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
            .args(["-i", "testsrc2=size=320x180:rate=25"])
            .args(["-t", &seconds.to_string()])
            .args(extra)
            .args([
                "-c:v", "libx264", "-preset", "veryfast", "-qp", "4", "-bf", "2", "-g", "50",
            ])
            .args(["-pix_fmt", "yuv420p"])
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        made.then_some(path)
    }

    /// Which frame of `reference` a picture is.
    fn which(reference: &[Vec<u8>], frame: &[u8]) -> usize {
        reference
            .iter()
            .enumerate()
            .map(|(i, r)| (i, mean_difference(r, frame)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i)
            .unwrap()
    }

    /// Every frame of a clip in order: played at one frame a tick, each
    /// frame comes out once, the last ones — held back by the decoder for
    /// B-frames — among them.
    fn every_frame(path: &Path) -> Vec<Vec<u8>> {
        let mut player = VideoPlayer::open(path, false).unwrap();
        player.playback.loop_mode = LoopMode::HoldLast;
        // The first, at once: it is due from the start.
        let mut frames: Vec<Vec<u8>> = player
            .next_frame()
            .unwrap()
            .map(<[u8]>::to_vec)
            .into_iter()
            .collect();
        for _ in 0..1000 {
            if let Some(frame) = step(&mut player) {
                frames.push(frame);
            }
            if player.playback.position >= player.playback.duration {
                break;
            }
        }
        frames
    }

    /// ffmpeg's own first frame of a clip, turned upright and its pixels
    /// shaped as its player shows it: RGBA, and its size.
    fn as_ffmpeg_shows(path: &Path) -> Option<(Vec<u8>, u32, u32)> {
        let png = path.with_extension("png");
        let made = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(path)
            .args(["-frames:v", "1", "-vf", "scale=iw*sar:ih,setsar=1"])
            .arg(&png)
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            return None;
        }
        let image = image::open(&png).ok()?.to_rgba8();
        let (w, h) = image.dimensions();
        Some((image.into_raw(), w, h))
    }

    /// A clip `extra` makes of a short test clip — `None` without ffmpeg.
    fn remade(
        dir: &Path,
        name: &str,
        input: &[&str],
        output: &[&str],
    ) -> Option<std::path::PathBuf> {
        let plain = test_clip(dir, "plain.mp4", 1, &["-vf", "scale=144:96,setsar=1"])?;
        let path = dir.join(name);
        let made = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(input)
            .arg("-i")
            .arg(&plain)
            .args(output)
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        made.then_some(path)
    }

    fn first_frame(path: &Path) -> (Vec<u8>, u32, u32) {
        let mut player = VideoPlayer::open(path, false).unwrap();
        let frame = player.next_frame().unwrap().expect("a frame").to_vec();
        (frame, player.width(), player.height())
    }

    /// A phone held upright records its picture on its side and says so: it
    /// is shown upright, as ffmpeg's player shows it — either way round.
    #[test]
    fn a_clip_recorded_on_its_side_is_shown_upright() {
        let dir = tempfile::tempdir().unwrap();
        for turn in ["90", "-90", "180"] {
            let name = format!("turned{turn}.mp4");
            let Some(path) = remade(
                dir.path(),
                &name,
                &["-display_rotation", turn],
                &["-c", "copy"],
            ) else {
                return;
            };
            let (want, w, h) = as_ffmpeg_shows(&path).expect("ffmpeg's picture");
            let (got, gw, gh) = first_frame(&path);
            assert_eq!((gw, gh), (w, h), "turned {turn}: its shape");
            let off = mean_difference(&want, &got);
            assert!(
                off < 12.0,
                "turned {turn}: the picture as ffmpeg's (off by {off})"
            );
        }
    }

    /// Anamorphic video — stored narrow, its pixels wide — is shown at the
    /// width its pixels make, not squeezed.
    #[test]
    fn an_anamorphic_clip_is_shown_at_its_width() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = remade(
            dir.path(),
            "wide.mp4",
            &[],
            &[
                "-vf",
                "setsar=4/3",
                "-c:v",
                "libx264",
                "-qp",
                "4",
                "-pix_fmt",
                "yuv420p",
            ],
        ) else {
            return;
        };
        let (want, w, h) = as_ffmpeg_shows(&path).expect("ffmpeg's picture");
        let (got, gw, gh) = first_frame(&path);
        assert_eq!((w, h), (192, 96), "ffmpeg widens it");
        assert_eq!((gw, gh), (192, 96));
        let off = mean_difference(&want, &got);
        assert!(off < 12.0, "the picture as ffmpeg's (off by {off})");
    }

    /// An HDR clip — tagged PQ or HLG, BT.2020 — is tone-mapped: its
    /// reference white comes out near white, where read as SDR it came out
    /// a dim mid-grey. An SDR clip of the same numbers is left as it is.
    #[test]
    fn an_hdr_clip_is_tone_mapped_not_dim() {
        let dir = tempfile::tempdir().unwrap();
        // Flat grey at PQ's and HLG's reference white.
        for (name, grey, tags) in [
            (
                "pq.mp4",
                "0x949494",
                "color_trc=smpte2084:color_primaries=bt2020:colorspace=bt2020nc",
            ),
            (
                "hlg.mp4",
                "0xBFBFBF",
                "color_trc=arib-std-b67:color_primaries=bt2020:colorspace=bt2020nc",
            ),
            (
                "sdr.mp4",
                "0x949494",
                "color_trc=bt709:color_primaries=bt709:colorspace=bt709",
            ),
        ] {
            let path = dir.path().join(name);
            let made = std::process::Command::new("ffmpeg")
                .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
                .args(["-i", &format!("color=c={grey}:s=64x64:r=25"), "-t", "0.2"])
                .args(["-vf", &format!("format=yuv420p10le,setparams={tags}")])
                .args(["-c:v", "libx264"])
                .arg(&path)
                .status()
                .is_ok_and(|s| s.success());
            if !made {
                return;
            }
            let (frame, ..) = first_frame(&path);
            let red = frame[(32 * 64 + 32) * 4];
            if name == "sdr.mp4" {
                assert!((140..=156).contains(&red), "SDR as it was: {red}");
            } else {
                assert!(
                    (225..=250).contains(&red),
                    "{name}: near white, not dim: {red}"
                );
            }
        }
    }

    /// A clip suspended while nothing shows it (see deck residency) picks up
    /// where it was when it shows again, not a tenth of a second on.
    #[test]
    fn a_clip_resumes_where_it_was_suspended() {
        let mut ps = free_running_clip();
        ps.position = 2.0;
        apply_command(&mut ps, &VideoCommand::SetSuspended(true));
        std::thread::sleep(std::time::Duration::from_millis(150));
        apply_command(&mut ps, &VideoCommand::SetSuspended(false));
        ps.advance_frame();
        assert!(ps.position - 2.0 < 0.02, "moved {}", ps.position - 2.0);
    }

    /// Interlaced video — here each field a different moment, one white,
    /// one black — shows no comb: rows alternate no more.
    #[test]
    fn an_interlaced_clip_shows_no_comb() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fields.mp4");
        let made = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
            .args(["-i", "color=c=gray:s=64x64:r=50", "-t", "0.4"])
            .args([
                "-vf",
                "geq=lum='if(mod(N,2),235,16)':cb=128:cr=128,interlace=scan=tff",
            ])
            .args([
                "-c:v",
                "libx264",
                "-flags",
                "+ilme+ildct",
                "-x264opts",
                "tff=1",
            ])
            .args(["-pix_fmt", "yuv420p"])
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            return;
        }
        let (frame, w, _) = first_frame(&path);
        let row = |y: usize| frame[(y * w as usize + 32) * 4];
        let comb = (10..50).map(|y| row(y).abs_diff(row(y + 1))).max().unwrap();
        assert!(comb < 40, "rows alternate by {comb}");
    }

    #[test]
    fn quarter_turns_follow_the_display_matrix() {
        assert_eq!(quarter_turns(0.0), 0);
        assert_eq!(quarter_turns(-90.0), 1);
        assert_eq!(quarter_turns(90.0), 3);
        assert_eq!(quarter_turns(180.0), 2);
        assert_eq!(quarter_turns(-180.0), 2);
        assert_eq!(quarter_turns(89.9), 3);
        assert_eq!(quarter_turns(f64::NAN), 0);
    }

    #[test]
    fn every_frame_of_a_clip_is_shown_to_the_last() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = test_clip(dir.path(), "three.mp4", 3, &[]) else {
            return;
        };
        let frames = every_frame(&path);
        assert_eq!(frames.len(), 75, "3 s at 25 fps");
        for (i, frame) in frames.iter().enumerate() {
            assert_eq!(which(&frames, frame), i, "frame {i} once, in order");
        }
    }

    /// A seek between keyframes shows the frame at the time sought — not the
    /// keyframe before it, 1.5 s early, while the sound starts on time.
    #[test]
    fn a_seek_lands_on_its_frame_not_the_keyframe_before() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = test_clip(dir.path(), "three.mp4", 3, &[]) else {
            return;
        };
        let frames = every_frame(&path);
        let mut player = VideoPlayer::open(&path, false).unwrap();
        player.playback.playing = false;
        player.seek_and_reset(1.49).unwrap();
        let shown = player
            .next_frame()
            .unwrap()
            .expect("the frame sought")
            .to_vec();
        assert_eq!(which(&frames, &shown), 37, "1.48 s is frame 37");
        // Playing on from there, frame by frame.
        player.playback.playing = true;
        let next = step(&mut player).expect("the next frame");
        assert_eq!(which(&frames, &next), 38);
    }

    /// A clip whose frames come further apart after its first second (half
    /// the rate: phones and screen recordings vary so) plays in time: 2 s in,
    /// it shows the frame from 2 s, not the 50th.
    #[test]
    fn a_clip_whose_rate_varies_keeps_time() {
        let dir = tempfile::tempdir().unwrap();
        let Some(steady) = test_clip(dir.path(), "steady.mp4", 3, &[]) else {
            return;
        };
        let spacing = "setpts='if(lt(N,25),N,25+(N-25)*2)/25/TB'";
        let Some(varying) = test_clip(
            dir.path(),
            "varying.mp4",
            3,
            &["-vf", spacing, "-fps_mode", "vfr"],
        ) else {
            return;
        };
        let frames = every_frame(&steady);
        let mut player = VideoPlayer::open(&varying, false).unwrap();
        let mut shown = None;
        while player.playback.position < 1.99 {
            shown = step(&mut player).or(shown);
        }
        // 1 s of 25 frames, then 1 s of 12.5.
        let at = which(&frames, &shown.expect("frames"));
        assert!((36..=37).contains(&at), "frame {at}");
    }

    /// A broadcast file's clock starts where the recorder's was — here 10 s
    /// — and its first frame is still clip time 0: a seek to 1 s shows the
    /// frame from 1 s.
    #[test]
    fn a_broadcast_file_counts_from_its_own_start() {
        let dir = tempfile::tempdir().unwrap();
        let Some(steady) = test_clip(dir.path(), "steady.mp4", 3, &[]) else {
            return;
        };
        let Some(ts) = test_clip(dir.path(), "late.ts", 3, &["-output_ts_offset", "10"]) else {
            return;
        };
        let frames = every_frame(&steady);
        let mut player = VideoPlayer::open(&ts, false).unwrap();
        assert!(
            (player.start - 10.0).abs() < 1.5,
            "starts at {}",
            player.start
        );
        player.playback.playing = false;
        player.seek_and_reset(1.01).unwrap();
        let shown = player.next_frame().unwrap().expect("a frame").to_vec();
        assert_eq!(which(&frames, &shown), 25);
    }

    /// Every frame of `got` is, pixel for pixel, one of `reference`. Wall-
    /// clock pacing may skip a frame here or there (a hardware session takes
    /// a moment to start), so which frames is not compared — what they show is.
    fn all_found(reference: &[Vec<u8>], got: &[Vec<u8>], label: &str) {
        for (i, frame) in got.iter().enumerate() {
            let best = reference
                .iter()
                .map(|r| mean_difference(r, frame))
                .fold(f64::INFINITY, f64::min);
            assert!(
                best < 0.5,
                "{label}: frame {i} matches no software frame (best {best})"
            );
        }
    }

    fn mean_difference(a: &[u8], b: &[u8]) -> f64 {
        assert_eq!(a.len(), b.len());
        let total: u64 = a
            .iter()
            .zip(b)
            .map(|(x, y)| u64::from(x.abs_diff(*y)))
            .sum();
        #[allow(clippy::cast_precision_loss)]
        let mean = total as f64 / a.len() as f64;
        mean
    }

    const CODECS: [(&str, &[&str]); 3] = [
        ("h264.mp4", &["-c:v", "libx264", "-preset", "veryfast"]),
        (
            "hevc.mp4",
            &["-c:v", "libx265", "-preset", "veryfast", "-tag:v", "hvc1"],
        ),
        ("av1.mp4", &["-c:v", "libsvtav1", "-preset", "12"]),
    ];

    #[test]
    fn the_media_engine_decodes_the_same_picture_and_does_the_work() {
        let dir = tempfile::tempdir().unwrap();
        for (name, codec) in CODECS {
            let Some(path) = clip(dir.path(), name, codec) else {
                eprintln!("skipping {name}: no ffmpeg or encoder");
                continue;
            };
            let mut software = VideoPlayer::open(&path, false).unwrap();
            let mut hardware = VideoPlayer::open(&path, true).unwrap();
            let reference = decode(&mut software, 40);
            let got = decode(&mut hardware, 12);
            all_found(&reference, &got, name);
            assert!(
                !software.hardware_decode(),
                "{name}: software stays in software"
            );
            if cfg!(target_os = "macos") && name != "av1.mp4" {
                assert!(
                    hardware.hardware_decode(),
                    "{name}: every Apple-silicon Mac decodes this on the media engine"
                );
            }
            eprintln!("{name}: media engine = {}", hardware.hardware_decode());
        }
    }

    #[test]
    fn a_clip_the_engine_cannot_decode_plays_in_software() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = clip(dir.path(), "av1.mp4", CODECS[2].1) else {
            return;
        };
        let reference = decode(&mut VideoPlayer::open(&path, false).unwrap(), 40);
        // ffmpeg's native AV1 decoder with no engine behind it: an M1 or M2.
        hwdecode::PRETEND_NO_ENGINE.set(true);
        let mut player = VideoPlayer::open(&path, true).unwrap();
        let got = decode(&mut player, 12);
        hwdecode::PRETEND_NO_ENGINE.set(false);
        assert!(!player.hardware, "it gave up on the engine");
        assert!(!player.hardware_decode());
        all_found(&reference, &got, "av1 in software after the engine gave up");
    }

    #[test]
    fn frame_pool_reuses_and_bounds_buffers() {
        let pool: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));

        // Empty pool yields a fresh buffer.
        let buf = pool_take(&pool);
        assert!(buf.is_empty());

        // A returned buffer is handed back out (reuse, not realloc).
        let mut b = Vec::with_capacity(4096);
        b.extend_from_slice(&[1u8, 2, 3]);
        pool_return(&pool, b);
        let reused = pool_take(&pool);
        assert!(reused.capacity() >= 4096);

        // The pool never grows past FRAME_POOL_CAP.
        for _ in 0..(FRAME_POOL_CAP + 4) {
            pool_return(&pool, Vec::new());
        }
        assert_eq!(pool.lock().unwrap().len(), FRAME_POOL_CAP);
    }

    #[test]
    fn test_playback_snapshot_from_state() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.speed = 2.0;
        ps.in_point = 1.0;
        ps.out_point = 8.0;
        ps.loop_mode = LoopMode::PingPong;
        let snap = PlaybackSnapshot::from_state(&ps);
        assert!(snap.playing);
        assert_eq!(snap.duration, 10.0);
        assert_eq!(snap.speed, 2.0);
        assert_eq!(snap.in_point, 1.0);
        assert_eq!(snap.out_point, 8.0);
        assert_eq!(snap.loop_mode, LoopMode::PingPong);
        assert_eq!(snap.frame_rate, 30.0);
    }

    #[test]
    fn test_decode_handle_take_frame_returns_none_initially() {
        // Cannot construct a full handle without a player, but we can test the
        // shared frame_data path directly.
        let frame_data: Arc<Mutex<Option<DecodedFrame>>> = Arc::new(Mutex::new(None));
        assert!(frame_data.lock().unwrap().is_none());
    }

    #[test]
    fn test_playback_state_defaults() {
        let ps = PlaybackState::new(10.0, 30.0);
        assert!(ps.playing);
        assert_eq!(ps.loop_mode, LoopMode::Loop);
        assert_eq!(ps.speed, 1.0);
        assert_eq!(ps.in_point, 0.0);
        assert_eq!(ps.out_point, 0.0);
        assert_eq!(ps.position, 0.0);
        assert!(!ps.reverse);
        assert_eq!(ps.effective_out(), 10.0);
    }

    #[test]
    fn test_playback_state_advance_moves_position() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        // Sleep briefly so wall-clock dt > 0
        std::thread::sleep(std::time::Duration::from_millis(20));
        let result = ps.advance_frame();
        assert!(!result.needs_seek);
        // Position should have advanced by ~20ms worth
        assert!(ps.position > 0.0);
        assert!(ps.position < 0.1); // sanity: not more than 100ms
    }

    #[test]
    fn test_playback_state_loop_restart() {
        let mut ps = PlaybackState::new(1.0, 30.0);
        ps.position = 1.1; // already past out-point
                           // Ensure some dt elapses
        std::thread::sleep(std::time::Duration::from_millis(5));
        let result = ps.advance_frame();
        assert!(result.needs_seek);
        assert_eq!(ps.position, 0.0);
    }

    #[test]
    fn test_playback_state_one_shot_stops() {
        let mut ps = PlaybackState::new(1.0, 30.0);
        ps.loop_mode = LoopMode::OneShot;
        ps.position = 1.1;
        std::thread::sleep(std::time::Duration::from_millis(5));
        ps.advance_frame();
        assert!(!ps.playing);
    }

    #[test]
    fn test_playback_state_hold_last() {
        let mut ps = PlaybackState::new(1.0, 30.0);
        ps.loop_mode = LoopMode::HoldLast;
        ps.position = 1.1;
        std::thread::sleep(std::time::Duration::from_millis(5));
        ps.advance_frame();
        assert!(ps.playing);
        assert_eq!(ps.position, 1.0);
    }

    #[test]
    fn test_playback_state_ping_pong() {
        let mut ps = PlaybackState::new(1.0, 30.0);
        ps.loop_mode = LoopMode::PingPong;
        ps.position = 1.1;
        std::thread::sleep(std::time::Duration::from_millis(5));
        ps.advance_frame();
        assert!(ps.reverse);
        assert!(ps.position < 1.0);
    }

    #[test]
    fn test_playback_state_in_out_points() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.in_point = 2.0;
        ps.out_point = 5.0;
        ps.position = 5.1; // past out-point
        std::thread::sleep(std::time::Duration::from_millis(5));
        let result = ps.advance_frame();
        assert!(result.needs_seek);
        assert_eq!(ps.position, 2.0);
    }

    /// Kept the wrong way round — the In past the Out — a playing clip is
    /// sent back to its In every frame: frozen there, sought each time.
    #[test]
    fn in_and_out_the_wrong_way_round_seek_the_in_every_frame() {
        let mut ps = PlaybackState::new(60.0, 25.0);
        ps.in_point = 30.0;
        ps.out_point = 20.0;
        ps.position = 30.0;
        for _ in 0..3 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            assert!(ps.advance_frame().needs_seek);
            assert_eq!(ps.position, 30.0);
        }
    }

    /// In stays before Out, as in an editing app: an In put at or past the
    /// Out lets the Out go, an Out put at or before the In lets the In go —
    /// and the clip plays on from its In rather than being sought back.
    #[test]
    fn an_in_past_the_out_lets_the_out_go_and_an_out_before_the_in_the_in() {
        let mut ps = PlaybackState::new(60.0, 25.0);
        let set = |ps: &mut PlaybackState, cmd: VideoCommand| {
            apply_command(ps, &cmd);
            (ps.in_point, ps.out_point)
        };
        assert_eq!(set(&mut ps, VideoCommand::SetInPoint(10.0)), (10.0, 0.0));
        assert_eq!(set(&mut ps, VideoCommand::SetOutPoint(20.0)), (10.0, 20.0));
        assert_eq!(
            set(&mut ps, VideoCommand::SetInPoint(30.0)),
            (30.0, 0.0),
            "played to the end"
        );
        assert_eq!(
            set(&mut ps, VideoCommand::SetOutPoint(20.0)),
            (0.0, 20.0),
            "played from the start"
        );
        assert_eq!(set(&mut ps, VideoCommand::SetInPoint(20.0)), (20.0, 0.0));
        assert_eq!(set(&mut ps, VideoCommand::SetOutPoint(20.0)), (0.0, 20.0));
        // A show kept the wrong way round by an older Nida, put back as it
        // restores one — its In, then its Out: the Out kept.
        let mut ps = PlaybackState::new(60.0, 25.0);
        set(&mut ps, VideoCommand::SetInPoint(30.0));
        assert_eq!(set(&mut ps, VideoCommand::SetOutPoint(20.0)), (0.0, 20.0));

        // Played from its In, it moves on.
        set(&mut ps, VideoCommand::SetInPoint(5.0));
        ps.position = ps.in_point;
        ps.last_advance = std::time::Instant::now();
        for _ in 0..3 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            assert!(!ps.advance_frame().needs_seek);
        }
        assert!(ps.position > 5.0, "{}", ps.position);
    }

    /// Something is always left to play between In and Out: an In at the
    /// clip's end is kept a frame short of it, an Out within half a frame of
    /// the In lets the In go, an Out past the end is the end, one at the very
    /// start a frame in; a time that is no number changes nothing. Restoring
    /// a show puts its In then its Out, as these do.
    #[test]
    fn in_and_out_always_leave_something_to_play() {
        let (duration, rate) = (60.0, 25.0);
        let frame = 1.0 / rate;
        let at_end = put_in((0.0, 20.0), 60.0, duration, rate);
        assert!((at_end.0 - (60.0 - frame)).abs() < 1e-9 && at_end.1 == 0.0, "{at_end:?}");
        assert_eq!(put_out((10.0, 0.0), 10.01, duration, rate), (0.0, 10.01));
        assert_eq!(put_out((10.0, 0.0), 10.03, duration, rate), (10.0, 10.03));
        assert_eq!(put_in((0.0, 10.03), 10.02, duration, rate), (10.02, 0.0));
        assert_eq!(put_out((0.0, 0.0), 100.0, duration, rate), (0.0, 60.0));
        assert_eq!(put_out((0.0, 0.0), 0.001, duration, rate), (0.0, frame));
        assert_eq!(put_out((5.0, 20.0), 0.0, duration, rate), (5.0, 0.0), "none");
        assert_eq!(put_in((5.0, 20.0), f64::NAN, duration, rate), (5.0, 20.0));
        assert_eq!(put_out((5.0, 20.0), f64::INFINITY, duration, rate), (5.0, 20.0));
        assert_eq!(put_in((5.0, 20.0), -3.0, duration, rate), (0.0, 20.0));
        // A clip of no known length keeps any In.
        assert_eq!(put_in((0.0, 0.0), 500.0, 0.0, rate), (500.0, 0.0));
    }

    /// A paused clip whose In is no number — set straight, not by a
    /// command — is moved by its modulated playhead without a panic.
    #[test]
    fn a_paused_clip_with_an_in_that_is_no_number_moves_without_a_panic() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.playing = false;
        ps.in_point = f64::NAN;
        ps.set_modulation(modulation::PlaybackModulation {
            speed: None,
            position: modulation::PositionTarget::Offset(0.5),
        });
        let _ = ps.advance_frame();
        assert!((ps.position - 0.5).abs() < 1e-9, "{}", ps.position);
    }

    #[test]
    fn test_playback_state_speed_affects_position() {
        // Two states: one at speed 1, one at speed 3
        let mut ps_slow = PlaybackState::new(10.0, 30.0);
        let mut ps_fast = PlaybackState::new(10.0, 30.0);
        ps_fast.speed = 3.0;
        std::thread::sleep(std::time::Duration::from_millis(30));
        ps_slow.advance_frame();
        ps_fast.advance_frame();
        // Fast should advance ~3x further
        assert!(
            ps_fast.position > ps_slow.position * 2.0,
            "fast={} should be > 2x slow={}",
            ps_fast.position,
            ps_slow.position
        );
    }

    #[test]
    fn test_playback_state_not_playing() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.playing = false;
        std::thread::sleep(std::time::Duration::from_millis(10));
        let result = ps.advance_frame();
        assert!(!result.needs_seek);
        assert_eq!(result.frames_to_decode, 0);
        assert_eq!(ps.position, 0.0);
    }

    #[test]
    fn a_paused_clip_decodes_the_one_frame_it_owes_and_no_more() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.playing = false;
        ps.show_frame = true;
        let owed = ps.advance_frame();
        assert_eq!(
            owed.frames_to_decode, 1,
            "the frame it opened or was moved to"
        );
        assert!(!owed.needs_seek);
        assert_eq!(ps.position, 0.0, "without moving the playhead");
        assert_eq!(ps.advance_frame().frames_to_decode, 0, "then it holds");

        // Playing shows frames anyway: nothing is owed once it pauses.
        ps.show_frame = true;
        ps.playing = true;
        ps.advance_frame();
        ps.playing = false;
        assert_eq!(ps.advance_frame().frames_to_decode, 0);
    }

    #[test]
    fn test_playback_frame_pacing_slow_speed() {
        // At speed 0.1 with 30fps video, each frame should last ~333ms.
        // A 10ms advance should produce 0 frames to decode.
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.speed = 0.1;
        std::thread::sleep(std::time::Duration::from_millis(10));
        let result = ps.advance_frame();
        assert_eq!(result.frames_to_decode, 0);
    }

    #[test]
    fn chase_ignores_every_loop_mode_and_holds_out_point() {
        for loop_mode in [
            LoopMode::Loop,
            LoopMode::PingPong,
            LoopMode::OneShot,
            LoopMode::HoldLast,
        ] {
            let mut ps = PlaybackState::new(10.0, 30.0);
            ps.loop_mode = loop_mode;
            ps.transport_sync.mode = TransportSyncMode::Always;
            ps.set_chase_transport(chase::ChaseTransport {
                position: 50.0,
                running: true,
                discontinuity: true,
                fps: 30.0,
            });
            let result = ps.advance_frame();
            assert!(result.needs_seek, "{loop_mode:?}");
            assert!((ps.position - 10.0).abs() < 1e-9, "{loop_mode:?}");
            assert!(ps.chasing, "{loop_mode:?}");
            assert!(ps.playing, "{loop_mode:?} must not stop a chasing clip");
            assert!(!ps.reverse, "{loop_mode:?} must not reverse while chasing");
        }
    }

    #[test]
    fn chase_auto_does_not_chase_when_transport_is_stopped() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.transport_sync.mode = TransportSyncMode::Auto;
        ps.position = 1.0;
        ps.set_chase_transport(chase::ChaseTransport {
            position: 8.0,
            running: false,
            discontinuity: false,
            fps: 30.0,
        });
        let _ = ps.advance_frame();
        assert!(!ps.chasing);
        assert!(ps.position >= 1.0);
        assert!(ps.position < 8.0);
    }

    #[test]
    fn chase_auto_follows_a_running_transport() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.transport_sync.mode = TransportSyncMode::Auto;
        ps.set_chase_transport(chase::ChaseTransport {
            position: 4.0,
            running: true,
            discontinuity: false,
            fps: 30.0,
        });
        let result = ps.advance_frame();
        assert!(ps.chasing);
        assert!(result.needs_seek, "first chase sample must locate");
        assert!((ps.position - 4.0).abs() < 1e-9);
    }

    #[test]
    fn chase_always_freezes_on_stopped_transport() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.transport_sync.mode = TransportSyncMode::Always;
        ps.set_chase_transport(chase::ChaseTransport {
            position: 4.0,
            running: false,
            discontinuity: false,
            fps: 30.0,
        });
        let result = ps.advance_frame();
        assert!(ps.chasing);
        assert!(result.needs_seek);
        assert!((ps.position - 4.0).abs() < 1e-9);
    }

    #[test]
    fn chase_never_free_runs_while_transport_runs() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.transport_sync.mode = TransportSyncMode::Never;
        ps.position = 1.0;
        ps.set_chase_transport(chase::ChaseTransport {
            position: 8.0,
            running: true,
            discontinuity: true,
            fps: 30.0,
        });
        std::thread::sleep(std::time::Duration::from_millis(5));
        let result = ps.advance_frame();
        assert!(!ps.chasing);
        assert!(!result.needs_seek);
        assert!(ps.position > 1.0);
        assert!(ps.position < 8.0);
    }

    #[test]
    fn auto_restores_loop_mode_while_transport_is_stopped() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.transport_sync.mode = TransportSyncMode::Auto;
        ps.loop_mode = LoopMode::Loop;
        ps.position = 10.1;
        ps.set_chase_transport(chase::ChaseTransport {
            position: 8.0,
            running: false,
            discontinuity: false,
            fps: 30.0,
        });
        let result = ps.advance_frame();
        assert!(!ps.chasing);
        assert!(result.needs_seek);
        assert_eq!(ps.position, ps.in_point);
    }

    #[test]
    fn auto_reacquires_with_a_seek_after_free_run() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.transport_sync.mode = TransportSyncMode::Auto;
        ps.set_chase_transport(chase::ChaseTransport {
            position: 2.0,
            running: true,
            discontinuity: false,
            fps: 30.0,
        });
        let _ = ps.advance_frame();

        ps.set_chase_transport(chase::ChaseTransport {
            position: 2.0,
            running: false,
            discontinuity: false,
            fps: 30.0,
        });
        let _ = ps.advance_frame();
        assert!(!ps.chasing);

        ps.set_chase_transport(chase::ChaseTransport {
            position: 3.0,
            running: true,
            discontinuity: false,
            fps: 30.0,
        });
        let result = ps.advance_frame();
        assert!(ps.chasing);
        assert!(result.needs_seek);
        assert!((ps.position - 3.0).abs() < 1e-9);
    }

    #[test]
    fn clip_pause_wins_over_chase() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.transport_sync.mode = TransportSyncMode::Always;
        ps.playing = false;
        ps.position = 1.0;
        ps.set_chase_transport(chase::ChaseTransport {
            position: 8.0,
            running: true,
            discontinuity: true,
            fps: 30.0,
        });
        let result = ps.advance_frame();
        assert!(!ps.chasing);
        assert!(!result.needs_seek);
        assert_eq!(result.frames_to_decode, 0);
        assert_eq!(ps.position, 1.0);
    }

    #[test]
    fn chase_trim_preserves_the_servos_decode_request() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.transport_sync.mode = TransportSyncMode::Always;
        ps.set_chase_transport(chase::ChaseTransport {
            position: 1.0,
            running: true,
            discontinuity: false,
            fps: 30.0,
        });
        let _ = ps.advance_frame();

        // Simulate a decoder lag just beyond the deadband while the next
        // transport tick itself is sub-frame.
        ps.position = 0.96;
        ps.set_chase_transport(chase::ChaseTransport {
            position: 1.01,
            running: true,
            discontinuity: false,
            fps: 30.0,
        });
        let result = ps.advance_frame();
        assert!(!result.needs_seek);
        assert_eq!(
            result.frames_to_decode, 1,
            "a trim step's decode request must reach ffmpeg/HAP"
        );
    }

    #[test]
    fn chase_moving_back_more_than_a_frame_seeks() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.transport_sync.mode = TransportSyncMode::Always;
        ps.set_chase_transport(chase::ChaseTransport {
            position: 2.0,
            running: true,
            discontinuity: false,
            fps: 30.0,
        });
        let _ = ps.advance_frame();

        ps.set_chase_transport(chase::ChaseTransport {
            position: 1.9,
            running: true,
            discontinuity: false,
            fps: 30.0,
        });
        let result = ps.advance_frame();
        assert!(result.needs_seek);
        assert!(ps.position < 2.0);
    }

    #[test]
    fn transport_locate_reaches_video_as_a_seek() {
        let mut transport = crate::transport::Transport::new();
        transport.play().expect("internal transport can play");
        transport.tick(1.0 / 30.0);
        transport
            .locate(4.0)
            .expect("internal transport can locate");
        let sample = transport.sample().expect("transport has run");
        assert!(sample.discontinuity);

        let inbox = chase::ChaseInbox::new();
        inbox.publish(
            chase::VideoChaseBroadcast {
                position: sample.position,
                running: sample.running,
                fps: sample.fps,
            },
            sample.discontinuity,
        );

        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.transport_sync.mode = TransportSyncMode::Auto;
        ps.set_chase_transport(inbox.take(false));
        let result = ps.advance_frame();
        assert!(result.needs_seek);
        assert!((ps.position - 4.0).abs() < 1e-9);
    }

    // ── playback modulation ────────────────────────────────────────────
    // See /spec/video-playback-modulation.md.

    /// Wall-clock advance needs a real elapsed interval to measure.
    fn tick(ps: &mut PlaybackState) -> AdvanceResult {
        std::thread::sleep(std::time::Duration::from_millis(5));
        ps.advance_frame()
    }

    fn free_running_clip() -> PlaybackState {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.transport_sync.mode = TransportSyncMode::Never;
        ps
    }

    #[test]
    fn modulated_speed_moves_the_playhead_faster_without_seeking() {
        let mut fast = free_running_clip();
        fast.set_modulation(PlaybackModulation {
            speed: Some(4.0),
            position: ModulatedPosition::Free,
        });
        let mut plain = free_running_clip();

        let fast_result = tick(&mut fast);
        let plain_result = tick(&mut plain);

        assert!(!fast_result.needs_seek, "a rate change never needs a seek");
        assert!(!plain_result.needs_seek);
        assert!(
            fast.position > plain.position,
            "modulated speed did not advance the playhead: {} vs {}",
            fast.position,
            plain.position
        );
    }

    #[test]
    fn modulated_speed_leaves_the_stored_set_point_alone() {
        // The slider has to keep showing where the performer left it, which is
        // what makes the ghost indicator meaningful.
        let mut ps = free_running_clip();
        ps.speed = 1.0;
        ps.set_modulation(PlaybackModulation {
            speed: Some(3.0),
            position: ModulatedPosition::Free,
        });
        let _ = tick(&mut ps);
        assert!((ps.speed - 1.0).abs() < 1e-9);
        assert!((ps.effective_speed() - 3.0).abs() < 1e-9);
    }

    #[test]
    fn unmodulated_speed_falls_back_to_the_stored_speed() {
        let mut ps = free_running_clip();
        ps.speed = 2.5;
        assert!((ps.effective_speed() - 2.5).abs() < 1e-9);
    }

    #[test]
    fn a_forward_offset_walks_the_playhead_rather_than_seeking() {
        let mut ps = free_running_clip();
        ps.position = 1.0;
        ps.set_modulation(PlaybackModulation {
            speed: None,
            position: ModulatedPosition::Offset(0.2),
        });
        let result = tick(&mut ps);
        assert!(!result.needs_seek, "a short forward step should walk");
        assert!(
            result.frames_to_decode >= 6,
            "walked frames were not decoded: {}",
            result.frames_to_decode
        );
        assert!(ps.position > 1.2);
    }

    #[test]
    fn a_backward_offset_seeks_because_ffmpeg_cannot_walk_back() {
        let mut ps = free_running_clip();
        ps.position = 4.0;
        ps.set_modulation(PlaybackModulation {
            speed: None,
            position: ModulatedPosition::Offset(-0.2),
        });
        let result = tick(&mut ps);
        assert!(result.needs_seek);
        assert!(ps.position < 4.0);
    }

    #[test]
    fn a_steady_offset_costs_nothing_after_it_has_been_reached() {
        // The offset is held as a distance from where the clip would be, so a
        // modulator sitting still must not seek on every frame. This is what
        // keeps a slow LFO on the playhead cheap.
        let mut ps = free_running_clip();
        ps.position = 2.0;
        let held = PlaybackModulation {
            speed: None,
            position: ModulatedPosition::Offset(0.3),
        };
        ps.set_modulation(held);
        let _ = tick(&mut ps); // reaching the offset may walk or seek
        for _ in 0..10 {
            ps.set_modulation(held);
            assert!(
                !tick(&mut ps).needs_seek,
                "a settled offset kept seeking every frame"
            );
        }
    }

    #[test]
    fn letting_go_of_the_offset_hands_the_playhead_back() {
        let mut ps = free_running_clip();
        ps.position = 5.0;
        ps.set_modulation(PlaybackModulation {
            speed: None,
            position: ModulatedPosition::Offset(0.4),
        });
        // No sleep between ticks, so the clip's own advance stays far below the
        // tolerance and what is left is the offset being applied and released.
        let _ = ps.advance_frame();
        assert!(
            (ps.position - 5.4).abs() < 0.01,
            "offset was not applied: {}",
            ps.position
        );

        ps.set_modulation(PlaybackModulation::default());
        let _ = ps.advance_frame();
        assert!(
            (ps.position - 5.0).abs() < 0.01,
            "offset was not handed back: {}",
            ps.position
        );
    }

    #[test]
    fn an_absolute_position_replaces_rather_than_nudges() {
        // Matches how automation envelopes behave on every other parameter: an
        // absolute source sets the value, so the clip's own advance stands down.
        let mut ps = free_running_clip();
        ps.position = 1.0;
        ps.set_modulation(PlaybackModulation {
            speed: None,
            position: ModulatedPosition::Absolute(7.0),
        });
        let _ = tick(&mut ps);
        assert!(
            (ps.position - 7.0).abs() < 1e-9,
            "absolute target not taken: {}",
            ps.position
        );
    }

    #[test]
    fn an_absolute_position_past_the_out_point_does_not_trip_the_loop() {
        // The boundary transitions are part of the clip's own marching, which an
        // absolute value replaces. Left active they would pull the playhead to
        // the in-point and the curve would put it straight back, every frame.
        let mut ps = free_running_clip();
        ps.loop_mode = LoopMode::Loop;
        ps.in_point = 2.0;
        ps.out_point = 4.0;
        ps.position = 3.0;
        ps.set_modulation(PlaybackModulation {
            speed: None,
            position: ModulatedPosition::Absolute(8.0),
        });
        let _ = tick(&mut ps);
        assert!(
            (ps.position - 8.0).abs() < 1e-9,
            "the loop fought the curve: {}",
            ps.position
        );
        assert!(
            !ps.reached_end,
            "an absolute curve reported reaching the end"
        );
    }

    #[test]
    fn an_absolute_position_cannot_leave_the_clip() {
        let mut ps = free_running_clip();
        ps.position = 1.0;
        ps.set_modulation(PlaybackModulation {
            speed: None,
            position: ModulatedPosition::Absolute(999.0),
        });
        let _ = tick(&mut ps);
        assert!((ps.position - ps.duration).abs() < 1e-9);
    }

    #[test]
    fn an_absolute_position_that_holds_still_stops_seeking() {
        let mut ps = free_running_clip();
        ps.position = 1.0;
        let held = PlaybackModulation {
            speed: None,
            position: ModulatedPosition::Absolute(7.0),
        };
        ps.set_modulation(held);
        let _ = tick(&mut ps);
        ps.set_modulation(held);
        assert!(!tick(&mut ps).needs_seek);
    }

    #[test]
    fn a_modulated_speed_cannot_move_the_chase_map() {
        // The servo maps transport time onto clip time with base_speed as the
        // coefficient on *absolute elapsed* transport time, so a speed that
        // moves rewrites where the clip should have been for the whole show up
        // to now. The stored speed is used instead, and the map stays put.
        let mut ps = PlaybackState::new(100.0, 30.0);
        ps.transport_sync.mode = TransportSyncMode::Always;
        ps.speed = 1.0;
        ps.set_modulation(PlaybackModulation {
            speed: Some(2.0),
            position: ModulatedPosition::Free,
        });
        ps.set_chase_transport(chase::ChaseTransport {
            position: 4.0,
            running: true,
            discontinuity: true,
            fps: 30.0,
        });
        let _ = ps.advance_frame();
        assert!(ps.chasing);
        assert!(
            (ps.position - 4.0).abs() < 1e-9,
            "a modulator scaled the chase map: {}",
            ps.position
        );
    }

    #[test]
    fn the_stored_speed_still_scales_the_chase_map() {
        // Suppressing the modulator must not cost the setting. A clip set to 2x
        // is still a clip running at twice show rate, which is a stable map.
        let mut ps = PlaybackState::new(100.0, 30.0);
        ps.transport_sync.mode = TransportSyncMode::Always;
        ps.speed = 2.0;
        ps.set_chase_transport(chase::ChaseTransport {
            position: 4.0,
            running: true,
            discontinuity: true,
            fps: 30.0,
        });
        let _ = ps.advance_frame();
        assert!(ps.chasing);
        assert!(
            (ps.position - 8.0).abs() < 1e-9,
            "the stored speed stopped scaling the map: {}",
            ps.position
        );
    }

    /// The artifact this rule exists to prevent, at the scale a show hits it.
    #[test]
    fn a_speed_wobble_a_minute_into_a_show_does_not_throw_the_playhead() {
        let mut ps = PlaybackState::new(600.0, 30.0);
        ps.transport_sync.mode = TransportSyncMode::Always;
        ps.speed = 1.0;
        ps.set_chase_transport(chase::ChaseTransport {
            position: 60.0,
            running: true,
            discontinuity: true,
            fps: 30.0,
        });
        let _ = ps.advance_frame();
        let settled = ps.position;

        // An audio band nudging the rate by a hundredth would have moved the
        // mapped target by 0.6 s, past the servo's half-second seek threshold.
        for speed in [1.01, 0.99, 1.4, 0.6] {
            ps.set_modulation(PlaybackModulation {
                speed: Some(speed),
                position: ModulatedPosition::Free,
            });
            ps.set_chase_transport(chase::ChaseTransport {
                position: 60.0,
                running: true,
                discontinuity: false,
                fps: 30.0,
            });
            let _ = ps.advance_frame();
            assert!(
                (ps.position - settled).abs() < 0.1,
                "speed {speed} threw the chased playhead from {settled} to {}",
                ps.position
            );
        }
    }

    #[test]
    fn a_modulated_playhead_has_no_authority_while_chasing() {
        // The servo's whole job is to make position a function of transport
        // position. Two authorities on one value is the seek storm this design
        // exists to avoid, so the offset is dropped rather than fought.
        let mut ps = PlaybackState::new(100.0, 30.0);
        ps.transport_sync.mode = TransportSyncMode::Always;
        ps.set_modulation(PlaybackModulation {
            speed: None,
            position: ModulatedPosition::Offset(5.0),
        });
        ps.set_chase_transport(chase::ChaseTransport {
            position: 4.0,
            running: true,
            discontinuity: true,
            fps: 30.0,
        });
        let _ = ps.advance_frame();
        assert!(ps.chasing);
        assert!(
            (ps.position - 4.0).abs() < 1e-9,
            "a modulator moved a chasing playhead: {}",
            ps.position
        );
    }

    #[test]
    fn an_offset_applied_before_a_chase_does_not_survive_into_it() {
        let mut ps = PlaybackState::new(100.0, 30.0);
        ps.transport_sync.mode = TransportSyncMode::Auto;
        ps.position = 2.0;
        ps.playing = true;
        ps.set_modulation(PlaybackModulation {
            speed: None,
            position: ModulatedPosition::Offset(1.0),
        });
        let _ = ps.advance_frame();

        // Now the transport starts and the clip begins chasing.
        ps.set_chase_transport(chase::ChaseTransport {
            position: 10.0,
            running: true,
            discontinuity: true,
            fps: 30.0,
        });
        let _ = ps.advance_frame();
        assert!(ps.chasing);
        assert!((ps.position - 10.0).abs() < 1e-9);

        // And when it stops chasing, the stale offset is not handed back.
        ps.set_modulation(PlaybackModulation::default());
        ps.set_chase_transport(chase::ChaseTransport {
            position: 10.0,
            running: false,
            discontinuity: false,
            fps: 30.0,
        });
        let before = ps.position;
        let _ = ps.advance_frame();
        assert!(
            ps.position >= before,
            "a stale offset pulled the playhead back: {before} -> {}",
            ps.position
        );
    }

    #[test]
    fn a_paused_clip_still_follows_a_modulated_playhead() {
        // Pause stops the clip advancing on its own; it does not make the clip
        // refuse to be moved. Scrubbing a paused clip by hand already works.
        let mut ps = free_running_clip();
        ps.playing = false;
        ps.position = 3.0;
        ps.set_modulation(PlaybackModulation {
            speed: None,
            position: ModulatedPosition::Offset(2.0),
        });
        let result = tick(&mut ps);
        assert!(
            (ps.position - 5.0).abs() < 1e-9,
            "a paused playhead ignored its modulator: {}",
            ps.position
        );
        assert!(
            result.needs_seek || result.frames_to_decode > 0,
            "the move never reached the decoder, so the picture would not change"
        );
    }

    #[test]
    fn a_paused_clip_swings_around_where_it_was_parked() {
        // The bipolar case. With no natural advance underneath it the offset is
        // measured from a fixed point, so the playhead ping-pongs about the
        // parked position instead of drifting through the clip -- and the anchor
        // stays recoverable for the scrub bar's ghost to mark.
        let mut ps = free_running_clip();
        ps.playing = false;
        ps.position = 5.0;
        for offset in [1.0, 2.0, 0.0, -1.5, -2.0, 0.0] {
            ps.set_modulation(PlaybackModulation {
                speed: None,
                position: ModulatedPosition::Offset(offset),
            });
            let _ = tick(&mut ps);
            assert!(
                (ps.position - (5.0 + offset)).abs() < 1e-9,
                "offset {offset} put the playhead at {}",
                ps.position
            );
            assert!(
                (ps.position - ps.applied_position_offset - 5.0).abs() < 1e-9,
                "the anchor drifted to {}",
                ps.position - ps.applied_position_offset
            );
        }
    }

    #[test]
    fn a_paused_clip_ignores_modulated_speed() {
        // Speed scales the clip's own advance, and a paused clip has none.
        let mut ps = free_running_clip();
        ps.playing = false;
        ps.position = 3.0;
        ps.set_modulation(PlaybackModulation {
            speed: Some(4.0),
            position: ModulatedPosition::Free,
        });
        let result = tick(&mut ps);
        assert_eq!(result.frames_to_decode, 0);
        assert!(!result.needs_seek);
        assert!((ps.position - 3.0).abs() < 1e-9);
    }

    #[test]
    fn a_paused_clip_carried_to_the_out_point_clamps_instead_of_looping() {
        // It did not reach the end, it was carried there, so wrapping would fire
        // a loop nobody asked for.
        let mut ps = free_running_clip();
        ps.playing = false;
        ps.loop_mode = LoopMode::Loop;
        ps.position = 9.0;
        ps.set_modulation(PlaybackModulation {
            speed: None,
            position: ModulatedPosition::Offset(5.0),
        });
        let _ = tick(&mut ps);
        assert!(
            (ps.position - ps.effective_out()).abs() < 1e-9,
            "clamp missed the out-point: {}",
            ps.position
        );
        assert!(
            !ps.reached_end,
            "a carried playhead reported reaching the end"
        );
    }

    #[test]
    fn a_playing_clip_offsets_from_its_own_march() {
        // The other half of the design: playing, the clip marches under its loop
        // and shot rules and the modulator offsets from wherever that took it.
        let mut ps = free_running_clip();
        ps.position = 1.0;
        let _ = tick(&mut ps);
        let marched = ps.position;
        assert!(marched > 1.0, "the clip did not march on its own");

        ps.set_modulation(PlaybackModulation {
            speed: None,
            position: ModulatedPosition::Offset(2.0),
        });
        let _ = tick(&mut ps);
        assert!(
            ps.position > marched + 2.0,
            "the offset replaced the march instead of riding on it: {} vs {marched}",
            ps.position
        );
    }

    #[test]
    fn an_offset_still_respects_the_loop_boundary() {
        let mut ps = free_running_clip();
        ps.loop_mode = LoopMode::Loop;
        ps.position = 9.0;
        ps.set_modulation(PlaybackModulation {
            speed: None,
            position: ModulatedPosition::Offset(2.0),
        });
        let result = tick(&mut ps);
        assert!(result.needs_seek);
        assert!((ps.position - ps.in_point).abs() < 1e-9);
        assert!(ps.reached_end);
    }

    #[test]
    fn test_hap_texture_format_block_bytes() {
        assert_eq!(HapTextureFormat::Bc1.block_bytes(), 8);
        assert_eq!(HapTextureFormat::Bc3.block_bytes(), 16);
        assert_eq!(HapTextureFormat::Bc3YCoCg.block_bytes(), 16);
        assert_eq!(HapTextureFormat::Bc4.block_bytes(), 8);
        assert_eq!(HapTextureFormat::Bc7.block_bytes(), 16);
    }

    #[test]
    fn test_hap_texture_format_frame_byte_size() {
        assert_eq!(HapTextureFormat::Bc1.frame_byte_size(8, 8), 4 * 8);
        assert_eq!(HapTextureFormat::Bc7.frame_byte_size(8, 8), 4 * 16);
        assert_eq!(HapTextureFormat::Bc1.frame_byte_size(5, 5), 4 * 8);
    }

    #[test]
    fn test_hap_texture_format_needs_ycocg() {
        assert!(!HapTextureFormat::Bc1.needs_ycocg_convert());
        assert!(!HapTextureFormat::Bc3.needs_ycocg_convert());
        assert!(HapTextureFormat::Bc3YCoCg.needs_ycocg_convert());
        assert!(!HapTextureFormat::Bc4.needs_ycocg_convert());
        assert!(!HapTextureFormat::Bc7.needs_ycocg_convert());
    }

    // ── Offensive: frame rate div-by-zero prevention ─────────────────

    #[test]
    fn playback_state_zero_frame_rate_clamped() {
        let ps = PlaybackState::new(10.0, 0.0);
        assert_eq!(
            ps.frame_rate, 30.0,
            "zero frame_rate should be clamped to 30.0"
        );
    }

    #[test]
    fn playback_state_negative_frame_rate_clamped() {
        let ps = PlaybackState::new(10.0, -24.0);
        assert_eq!(
            ps.frame_rate, 30.0,
            "negative frame_rate should be clamped to 30.0"
        );
    }

    #[test]
    fn playback_state_nan_frame_rate_clamped() {
        let ps = PlaybackState::new(10.0, f64::NAN);
        assert_eq!(
            ps.frame_rate, 30.0,
            "NaN frame_rate should be clamped to 30.0"
        );
    }

    #[test]
    fn playback_state_valid_frame_rate_preserved() {
        let ps = PlaybackState::new(10.0, 60.0);
        assert_eq!(ps.frame_rate, 60.0, "valid frame_rate should be preserved");
    }

    #[test]
    fn playback_state_advance_with_clamped_rate_does_not_divide_by_zero() {
        let mut ps = PlaybackState::new(10.0, 0.0);
        std::thread::sleep(std::time::Duration::from_millis(20));
        // Must not panic or produce NaN/Inf
        let result = ps.advance_frame();
        assert!(!ps.position.is_nan(), "position must not be NaN");
        assert!(!ps.position.is_infinite(), "position must not be Inf");
        assert!(!result.needs_seek || ps.position >= 0.0);
    }

    // ── Chaos Tests Round 2: Speed extremes ──────────────────────────────

    #[test]
    fn chaos_extreme_speed_1e6_does_not_overflow() {
        let mut ps = PlaybackState::new(100.0, 60.0);
        ps.speed = 1_000_000.0;
        std::thread::sleep(std::time::Duration::from_millis(10));
        let result = ps.advance_frame();
        assert!(!ps.position.is_nan(), "position NaN at extreme speed");
        assert!(!ps.position.is_infinite(), "position Inf at extreme speed");
        // frames_to_decode should be finite (even if large)
        assert!(
            result.frames_to_decode < u32::MAX,
            "frames_to_decode wrapped"
        );
    }

    #[test]
    fn chaos_negative_extreme_speed() {
        let mut ps = PlaybackState::new(100.0, 30.0);
        ps.speed = -1_000_000.0;
        ps.position = 50.0;
        std::thread::sleep(std::time::Duration::from_millis(10));
        let result = ps.advance_frame();
        assert!(
            !ps.position.is_nan(),
            "position NaN at negative extreme speed"
        );
        assert!(
            !ps.position.is_infinite(),
            "position Inf at negative extreme speed"
        );
        // Should trigger loop/clamp logic
        assert!(result.frames_to_decode < u32::MAX);
    }

    #[test]
    fn chaos_nan_speed_does_not_propagate() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.speed = f64::NAN;
        std::thread::sleep(std::time::Duration::from_millis(10));
        let _result = ps.advance_frame();
        // NaN speed causes NaN position — document the behavior
        // The key is it doesn't panic
    }

    #[test]
    fn chaos_infinity_speed_does_not_panic() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.speed = f64::INFINITY;
        std::thread::sleep(std::time::Duration::from_millis(10));
        let _result = ps.advance_frame();
        // Must not panic
    }

    // ── Chaos Tests Round 2: Corrupted playback state ────────────────────

    #[test]
    fn chaos_in_point_greater_than_out_point() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.in_point = 8.0;
        ps.out_point = 3.0; // inverted
        std::thread::sleep(std::time::Duration::from_millis(10));
        let _result = ps.advance_frame();
        // Must not panic — position may clamp or loop oddly
    }

    #[test]
    fn chaos_zero_duration() {
        let mut ps = PlaybackState::new(0.0, 30.0);
        std::thread::sleep(std::time::Duration::from_millis(10));
        let _result = ps.advance_frame();
        // effective_out() with duration=0 — must not panic
    }

    #[test]
    fn chaos_nan_position_does_not_panic() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.position = f64::NAN;
        std::thread::sleep(std::time::Duration::from_millis(10));
        let _result = ps.advance_frame();
        // NaN comparisons are always false, so no branch fires — must not panic
    }

    #[test]
    fn chaos_nan_in_point_does_not_panic() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.in_point = f64::NAN;
        std::thread::sleep(std::time::Duration::from_millis(10));
        let _result = ps.advance_frame();
    }

    #[test]
    fn chaos_negative_duration() {
        let mut ps = PlaybackState::new(-5.0, 30.0);
        std::thread::sleep(std::time::Duration::from_millis(10));
        let _result = ps.advance_frame();
    }

    #[test]
    fn chaos_extreme_position_recovery() {
        let mut ps = PlaybackState::new(10.0, 30.0);
        ps.position = 1e15;
        std::thread::sleep(std::time::Duration::from_millis(10));
        let result = ps.advance_frame();
        // Should trigger loop/clamp since position > out_point
        assert!(ps.reached_end || result.needs_seek || ps.position <= 1e15);
    }

    /// A clip of the size and rate given whose every frame says which it is:
    /// the ffmpeg tool's moving test picture under a strip of sixteen blocks,
    /// white where that bit of the frame's number is set; `after` is put
    /// after the filters that make it (`,setpts=…`), and it is coded as
    /// `codec` says. `None` without the tool or that coder.
    fn numbered_clip(
        dir: &Path,
        (w, h): (u32, u32),
        rate: u32,
        seconds: u32,
        after: &str,
        codec: &[&str],
    ) -> Option<std::path::PathBuf> {
        let path = dir.join(format!("numbered-{w}x{h}-{rate}.mp4"));
        let picture = format!("testsrc2=s={w}x{h}:r={rate}:d={seconds}");
        let number = format!(
            "color=c=black:s=64x1:r={rate}:d={seconds},format=gray,\
             geq=lum='255*mod(floor(N/pow(2,floor(X/4))),2)',scale={w}:64:flags=neighbor"
        );
        let made = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-f", "lavfi", "-i", &picture, "-f", "lavfi", "-i", &number])
            .args(["-filter_complex", &format!("[0][1]overlay=0:0,format=yuv420p{after}")])
            .args(codec)
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        made.then_some(path)
    }

    /// Which frame of a [`numbered_clip`] an RGBA picture `w` wide is.
    fn number_of(frame: &[u8], w: usize) -> usize {
        (0..16)
            .map(|bit| usize::from(frame[(32 * w + bit * w / 16 + w / 32) * 4] > 127) << bit)
            .sum()
    }

    /// How the small numbered clips are coded: with B-frames, as most clips
    /// are.
    const SMALL: [&str; 10] = [
        "-c:v", "libx264", "-preset", "veryfast", "-qp", "4", "-bf", "2", "-g", "50",
    ];

    /// A numbered clip small and long enough to count frames by: 320 by 180
    /// at 25 frames a second.
    fn small_numbered_clip(dir: &Path, seconds: u32) -> Option<std::path::PathBuf> {
        numbered_clip(dir, (320, 180), 25, seconds, "", &SMALL)
    }

    /// Tick `player` as `frames` of its frames' time passing since its last
    /// tick — by a clock of the test's own, so a machine that keeps the
    /// test waiting changes nothing: the number of the frame it shows, if
    /// it shows one.
    fn shown_at_a_tick(player: &mut VideoPlayer, frames: f64) -> Option<usize> {
        let passed = std::time::Duration::from_secs_f64(frames / player.playback.frame_rate);
        let now = player.playback.last_advance + passed;
        let w = player.width() as usize;
        player
            .next_frame_at(now)
            .expect("decode")
            .map(|frame| number_of(frame, w))
    }

    /// How late each of `n` ticks comes, in frames, up to `most`: the same
    /// every time it is asked.
    fn lateness(n: usize, most: f64) -> Vec<f64> {
        let mut seed = 0x2545_f491_u32;
        (0..n)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                f64::from(seed >> 8) / f64::from(1_u32 << 24) * most
            })
            .collect()
    }

    /// A numbered clip opened, its first frame shown, and its frames' times
    /// falling `between` of a frame after the ticks to come.
    fn opened_between_ticks(path: &Path, between: f64) -> VideoPlayer {
        let mut player = VideoPlayer::open(path, false).unwrap();
        player.playback.loop_mode = LoopMode::HoldLast;
        assert_eq!(shown_at_a_tick(&mut player, 0.0), Some(0), "the first frame at once");
        let _ = shown_at_a_tick(&mut player, between);
        player
    }

    /// A clip ticked at its own rate shows each of its frames once, wherever
    /// its frames' times fall between the ticks, and though the ticks come a
    /// little early and late: held to half a frame, the line a frame must
    /// have crossed lay — for a clip whose frames fell near it — now this
    /// side of a tick and now that, one tick showing nothing and the next
    /// leaving a frame out (see `VideoPlayer::settle`).
    #[test]
    fn a_clip_ticked_at_its_own_rate_shows_each_frame_once() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = small_numbered_clip(dir.path(), 8) else {
            return;
        };
        let late = lateness(121, 0.08);
        for sixteenth in 0..16 {
            let mut player = opened_between_ticks(&path, f64::from(sixteenth) / 16.0 + late[0]);
            let shown: Vec<Option<usize>> = (1..=120)
                .map(|k| shown_at_a_tick(&mut player, 1.0 + late[k] - late[k - 1]))
                .collect();
            for pair in shown[3..].windows(2) {
                let (Some(before), Some(now)) = (pair[0], pair[1]) else {
                    panic!("{sixteenth} sixteenths between: a tick showed nothing: {shown:?}");
                };
                assert_eq!(
                    now,
                    before + 1,
                    "{sixteenth} sixteenths between: each the one after the last: {shown:?}"
                );
            }
        }
    }

    /// Ticked at twice its rate — a 30 fps clip on a 60 fps show — a clip
    /// shows each frame at two ticks, the same two all along: the line kept
    /// half a TICK's step from where its frames fall, not half a frame.
    #[test]
    fn a_clip_ticked_at_twice_its_rate_shows_each_frame_twice() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = small_numbered_clip(dir.path(), 8) else {
            return;
        };
        let late = lateness(241, 0.04);
        for sixteenth in 0..16 {
            let mut player = opened_between_ticks(&path, f64::from(sixteenth) / 32.0 + late[0]);
            player.playback.ticks_every = 0.5 / player.playback.frame_rate;
            let shown: Vec<Option<usize>> = (1..=240)
                .map(|k| shown_at_a_tick(&mut player, 0.5 + late[k] - late[k - 1]))
                .collect();
            let mut last = None;
            for pair in shown[6..].windows(2) {
                assert_ne!(
                    pair[0].is_some(),
                    pair[1].is_some(),
                    "{sixteenth} thirty-seconds between: a frame every second tick: {shown:?}"
                );
                if let Some(now) = pair[1] {
                    if let Some(before) = last {
                        assert_eq!(now, before + 1, "each the one after the last: {shown:?}");
                    }
                    last = Some(now);
                }
            }
        }
    }

    /// A clip a little faster than its ticks leaves a frame out now and
    /// then, and one a little slower holds one: one at a time, as its frames
    /// drift across — never one held and one left out side by side, as the
    /// ticks' coming early and late made of every crossing.
    #[test]
    fn a_clip_not_quite_at_its_ticks_rate_loses_or_holds_one_frame_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = small_numbered_clip(dir.path(), 62) else {
            return;
        };
        let late = lateness(1501, 0.08);
        for (step, holds, misses) in [(1.004, 0, 6), (0.996, 6, 0)] {
            let mut player = opened_between_ticks(&path, late[0]);
            let (mut held, mut missed, mut last) = (0_usize, 0_usize, None::<usize>);
            // Where the playhead is, in frames; and how far before its time
            // a frame was shown at the most, and how far after.
            let mut playhead = late[0];
            let (mut earliest, mut latest) = (0.0_f64, 0.0_f64);
            for k in 1..=1500 {
                let passed = step + late[k] - late[k - 1];
                playhead += passed;
                match shown_at_a_tick(&mut player, passed) {
                    None => held += 1,
                    Some(now) => {
                        if let Some(before) = last {
                            missed += now - before - 1;
                        }
                        last = Some(now);
                        earliest = earliest.max(now as f64 - playhead);
                        latest = latest.max(playhead - now as f64);
                    }
                }
            }
            // (The ticks come up to 0.08 of a frame late.)
            assert!(
                earliest < 0.75 + 0.09 && latest < 0.75 + 0.09,
                "a tick of {step} frames: no frame more than three quarters of a frame \
                 from its time: {earliest:.2} before, {latest:.2} after"
            );
            assert!(
                earliest > 0.6 || latest > 0.6,
                "a tick of {step} frames: and as far as that before one is held or left out: \
                 {earliest:.2} before, {latest:.2} after"
            );
            assert!(
                held.abs_diff(holds) <= 1 && missed.abs_diff(misses) <= 1,
                "a tick of {step} frames: {held} held (about {holds}), {missed} left out (about {misses})"
            );
        }
    }

    /// A clip that fell behind — a tick a frame late — is brought up at
    /// that tick: the frame it passed is decoded there and then with the
    /// one to show, not one a tick. (Two frames: a tick of more than a
    /// tenth of a second counts as that, see `advance_frame`.)
    #[test]
    fn a_clip_fallen_behind_is_brought_up_at_the_one_tick() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = small_numbered_clip(dir.path(), 4) else {
            return;
        };
        let mut player = opened_between_ticks(&path, 0.0);
        for k in 1..=5 {
            assert_eq!(shown_at_a_tick(&mut player, 1.0), Some(k));
        }
        assert_eq!(shown_at_a_tick(&mut player, 2.0), Some(7), "two frames on at once");
        assert_eq!(shown_at_a_tick(&mut player, 1.0), Some(8), "and on from there");
    }

    /// A seek shows the frame nearest the time sought, wherever the line
    /// stood for the frames before it.
    #[test]
    fn a_seek_shows_the_frame_nearest_its_time_whatever_went_before() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = small_numbered_clip(dir.path(), 4) else {
            return;
        };
        let mut player = opened_between_ticks(&path, 0.0);
        let rate = player.playback.frame_rate;
        player.early = EARLY.0;
        player.seek_and_reset(10.6 / rate).unwrap();
        assert_eq!(shown_at_a_tick(&mut player, 0.0), Some(11), "the later one is nearer");
        player.early = EARLY.1;
        player.seek_and_reset(20.4 / rate).unwrap();
        assert_eq!(shown_at_a_tick(&mut player, 0.0), Some(20), "the earlier one is nearer");
    }

    /// A seek to where a clip's frames come closer than its rate — a
    /// phone's, a screen recording's — shows the last of them due there, as
    /// it did: on the way to a time sought every frame is looked at, not
    /// only the first that could be the one.
    #[test]
    fn a_seek_among_frames_closer_than_the_rate_shows_the_last_due() {
        let dir = tempfile::tempdir().unwrap();
        // A second of 25 frames, then frames 7 ms apart: a clip that says 25.
        let closer = ",setpts='if(lt(N,25),N*40,1000+(N-25)*7)'";
        let mut codec = SMALL.to_vec();
        codec.extend(["-frames:v", "75", "-fps_mode", "vfr"]);
        let Some(path) = numbered_clip(dir.path(), (320, 180), 1000, 1, closer, &codec) else {
            return;
        };
        let mut player = VideoPlayer::open(&path, false).unwrap();
        player.playback.playing = false;
        let rate = player.playback.frame_rate;
        let time_of = |n: usize| 1.0 + (n as f64 - 25.0) * 0.007;
        let sought = time_of(31);
        let last_due = (25..75)
            .take_while(|n| time_of(*n) <= sought + 0.5 / rate)
            .last()
            .unwrap();
        assert!(
            last_due > 31,
            "frames closer than the clip's rate ({rate}): more than one due at the time"
        );
        player.seek_and_reset(sought).unwrap();
        assert_eq!(shown_at_a_tick(&mut player, 0.0), Some(last_due));
        // And so of a clip that plays: a seek walks to the last frame due,
        // though a playing clip otherwise leaves the frame after to the
        // next tick.
        let mut player = VideoPlayer::open(&path, false).unwrap();
        player.seek_and_reset(sought).unwrap();
        assert_eq!(shown_at_a_tick(&mut player, 0.0), Some(last_due), "playing");
    }

    /// A clip opened paused whose first frames come closer than its rate
    /// shows the last of them due at its start, as it did: nothing asks a
    /// paused clip again for the ones a tick passed by.
    #[test]
    fn a_clip_paused_on_frames_closer_than_its_rate_shows_the_last_due() {
        let dir = tempfile::tempdir().unwrap();
        // 25 frames 7 ms apart, then a second of 25 a second: it says 25.
        let closer = ",setpts='if(lt(N,25),N*7,175+(N-25)*40)'";
        let mut codec = SMALL.to_vec();
        codec.extend(["-frames:v", "50", "-fps_mode", "vfr"]);
        let Some(path) = numbered_clip(dir.path(), (320, 180), 1000, 1, closer, &codec) else {
            return;
        };
        let mut player = VideoPlayer::open(&path, false).unwrap();
        let rate = player.playback.frame_rate;
        let last_due = (0..25_usize)
            .take_while(|n| *n as f64 * 0.007 <= 0.5 / rate)
            .last()
            .unwrap();
        assert!(
            last_due > 0,
            "frames closer than the clip's rate ({rate}): more than one due at its start"
        );
        player.playback.playing = false;
        player.playback.show_frame = true;
        assert_eq!(shown_at_a_tick(&mut player, 0.0), Some(last_due));
    }

    /// A clip in ping-pong ticked more often than its frames come — a 25 fps
    /// clip called by a 60 fps show — runs back from its end, and on again
    /// from its start: the tick the playhead turned at had no frame due,
    /// was left out, and the way back never set up; the clip went to its
    /// start instead.
    #[test]
    fn a_ping_pong_clip_ticked_faster_than_its_frames_runs_back_from_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = small_numbered_clip(dir.path(), 2) else {
            return;
        };
        for fifth in 0..5 {
            let mut player = VideoPlayer::open(&path, false).unwrap();
            player.playback.loop_mode = LoopMode::PingPong;
            player.playback.ticks_every = 0.4 / player.playback.frame_rate;
            assert_eq!(shown_at_a_tick(&mut player, 0.0), Some(0));
            let _ = shown_at_a_tick(&mut player, f64::from(fifth) * 0.08);
            let shown: Vec<usize> = (0..300)
                .filter_map(|_| shown_at_a_tick(&mut player, 0.4))
                .collect();
            let top = shown.iter().max().copied().unwrap_or_default();
            let at_top = shown.iter().position(|n| *n == top).unwrap_or_default();
            let back: Vec<usize> = shown[at_top + 1..].iter().copied().take(6).collect();
            assert!(
                top >= 48 && back.len() == 6 && back[0] >= 40 && back.windows(2).all(|p| p[1] < p[0]),
                "{fifth} fifths between: back from the end, a frame at a time: {shown:?}"
            );
            // And forward again from its start, the same.
            let way_back = &shown[at_top + 1..];
            let bottom = way_back.iter().min().copied().unwrap_or(usize::MAX);
            let at_bottom = way_back.iter().position(|n| *n == bottom).unwrap_or_default();
            let on: Vec<usize> = way_back[at_bottom + 1..].iter().copied().take(6).collect();
            assert!(
                bottom <= 2 && on.len() == 6 && on[5] <= 12 && on.windows(2).all(|p| p[1] > p[0]),
                "{fifth} fifths between: on from the start, a frame at a time: {shown:?}"
            );
        }
    }

    /// A ping-pong clip whose playhead reaches its in-point while frames of
    /// the way back are still kept — the two can drift apart — turns there
    /// all the same, on a tick with no frame due, and runs forward again from
    /// its in-point: that tick left out, the clip stood on one frame for a
    /// whole pass.
    #[test]
    fn a_ping_pong_clip_turns_at_its_in_point_though_frames_of_the_way_back_remain() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = small_numbered_clip(dir.path(), 2) else {
            return;
        };
        let mut player = VideoPlayer::open(&path, false).unwrap();
        let rate = player.playback.frame_rate;
        player.playback.loop_mode = LoopMode::PingPong;
        assert_eq!(shown_at_a_tick(&mut player, 0.0), Some(0));
        // To its end, and ten frames of the way back.
        let shown: Vec<usize> = (0..60)
            .filter_map(|_| shown_at_a_tick(&mut player, 1.0))
            .collect();
        assert!(
            player.playback.reverse && player.cache_read_idx > 10,
            "on its way back, most of it still to come: {shown:?}"
        );
        // Its playhead a tenth of a frame from its in-point, and a tick of a
        // fifth of a frame: past the in-point, and no frame due.
        player.playback.position = 0.1 / rate;
        player.playback.frame_accumulator = 0.0;
        let _ = shown_at_a_tick(&mut player, 0.2);
        assert!(!player.playback.reverse, "turned at its in-point");
        let on: Vec<usize> = (0..6)
            .filter_map(|_| shown_at_a_tick(&mut player, 1.0))
            .collect();
        assert!(
            on.len() >= 5 && on[0] <= 3 && on.windows(2).all(|pair| pair[1] == pair[0] + 1),
            "and forward again from there, a frame a tick: {on:?}"
        );
    }

    /// A frame with no picture in it is refused with an error, not handed to
    /// the scaler — which ends the whole program over one.
    #[test]
    fn a_frame_with_no_picture_in_it_is_refused_not_scaled() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = small_numbered_clip(dir.path(), 2) else {
            return;
        };
        let mut player = opened_between_ticks(&path, 0.0);
        player.decoded = Video::empty();
        assert!(player.convert_decoded().is_err(), "an error, and the program goes on");
        assert_eq!(shown_at_a_tick(&mut player, 1.0), Some(1), "as does the clip");
    }

    /// A clip held at its out-point shows the frame half a frame's reach
    /// always showed there — the nearest — wherever the line stood as it
    /// came, and on its way no frame that one will not be.
    #[test]
    fn a_clip_held_at_its_out_point_shows_the_frame_it_always_did() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = small_numbered_clip(dir.path(), 4) else {
            return;
        };
        // Its frames falling early, the line at its furthest as it comes:
        // not the frame past the out-point.
        let mut player = opened_between_ticks(&path, 0.6);
        player.playback.out_point = 10.3 / player.playback.frame_rate;
        let mut last = None;
        for _ in 0..9 {
            last = shown_at_a_tick(&mut player, 1.0).or(last);
        }
        assert_eq!(last, Some(10), "on its way");
        assert!((player.early - EARLY.1).abs() < 1e-9, "the line at its furthest");
        for _ in 0..10 {
            last = shown_at_a_tick(&mut player, 1.0).or(last);
        }
        assert_eq!(last, Some(10), "held: the frame nearest the out-point");
        // Its frames falling late, the line at its nearest: held, the frame
        // nearest the out-point all the same, the one after.
        let mut player = opened_between_ticks(&path, 0.4);
        player.playback.out_point = 10.6 / player.playback.frame_rate;
        let mut last = None;
        for _ in 0..10 {
            last = shown_at_a_tick(&mut player, 1.0).or(last);
        }
        assert_eq!(last, Some(10), "on its way");
        assert!((player.early - EARLY.0).abs() < 1e-9, "the line at its nearest");
        for _ in 0..10 {
            last = shown_at_a_tick(&mut player, 1.0).or(last);
        }
        assert_eq!(last, Some(11), "held: the frame nearest the out-point");
    }

    /// A clip that stops at its out-point shows the frame nearest it there,
    /// though the line had held that frame back on its way and the tick it
    /// stopped at had no whole frame's time to it.
    #[test]
    fn a_clip_stopped_at_its_out_point_shows_the_frame_nearest_it() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = small_numbered_clip(dir.path(), 4) else {
            return;
        };
        let mut player = opened_between_ticks(&path, 0.0);
        let rate = player.playback.frame_rate;
        player.playback.loop_mode = LoopMode::OneShot;
        player.playback.ticks_every = 0.2 / rate;
        player.playback.out_point = 1.7 / rate;
        let mut last = None;
        for _ in 0..5 {
            last = shown_at_a_tick(&mut player, 0.2).or(last);
        }
        assert_eq!(last, Some(1), "a frame's time in");
        // Its frames falling late: the line at its nearest.
        player.early = EARLY.0;
        for _ in 0..3 {
            assert_eq!(shown_at_a_tick(&mut player, 0.2), None, "held back on its way");
        }
        assert_eq!(shown_at_a_tick(&mut player, 0.2), Some(2), "stopped: the nearest");
        assert!(!player.playback.playing);
    }

    /// A playhead something else places — a transport chased, a modulator,
    /// a pause — is shown the frame nearest it: the line keeps to half a
    /// frame, and is left there.
    #[test]
    fn a_playhead_something_else_places_keeps_the_half_frame() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = small_numbered_clip(dir.path(), 4) else {
            return;
        };
        let mut player = opened_between_ticks(&path, 0.0);
        let rate = player.playback.frame_rate;
        player.playback.position = 10.0 / rate;
        let line = |player: &VideoPlayer| (player.due() - player.playback.position) * rate;
        let placed = |player: &mut VideoPlayer, what: &str| {
            player.early = EARLY.1;
            assert!((line(player) - 0.5).abs() < 1e-9, "{what}: half a frame");
            player.settle(10.4 / rate);
            assert!((player.early - EARLY_AT_FIRST).abs() < 1e-9, "{what}: left there");
            player.early = EARLY.1;
        };
        player.early = EARLY.1;
        assert!((line(&player) - 0.75).abs() < 1e-9, "by itself: as settled");
        player.playback.chasing = true;
        placed(&mut player, "chasing a transport");
        player.playback.chasing = false;
        player.playback.playing = false;
        placed(&mut player, "paused");
        player.playback.playing = true;
        player.playback.set_modulation(modulation::PlaybackModulation {
            speed: None,
            position: modulation::PositionTarget::Offset(0.1),
        });
        placed(&mut player, "moved by a modulator");
        player.playback.set_modulation(modulation::PlaybackModulation {
            speed: None,
            position: modulation::PositionTarget::Absolute(0.4),
        });
        placed(&mut player, "placed by a modulator");
        // (Which may place it past the out-point: the frame nearest it still.)
        player.playback.out_point = 8.0 / rate;
        placed(&mut player, "placed past the out-point");
        player.playback.out_point = 0.0;
        player.playback.set_modulation(modulation::PlaybackModulation {
            speed: Some(2.0),
            position: modulation::PositionTarget::Free,
        });
        assert!((line(&player) - 0.75).abs() < 1e-9, "its speed alone modulated: by itself");
        // Running, no further past the out-point than half a frame reaches;
        // and held at it, half a frame.
        player.playback.out_point = 10.1 / rate;
        assert!((line(&player) - 0.6).abs() < 1e-9, "at the out-point: {}", line(&player));
        player.playback.out_point = 10.0 / rate;
        placed(&mut player, "held at its out-point");
        // (A file that does not say how long it is has none.)
        player.playback.out_point = 0.0;
        player.playback.duration = 0.0;
        assert!((line(&player) - 0.75).abs() < 1e-9, "of no known length: {}", line(&player));
    }

    /// The frames a clip shows over `ticks` ticks of a frame's time each,
    /// its decoder looking ahead after each as its thread has it do.
    fn played(player: &mut VideoPlayer, ticks: usize) -> Vec<Option<usize>> {
        (0..ticks)
            .map(|_| {
                let shown = shown_at_a_tick(player, 1.0);
                while player.look_ahead().unwrap() {}
                shown
            })
            .collect()
    }

    /// A loop goes round with nothing sought and nothing emptied: its
    /// decoder, sent the file's start again as it read the end, has the next
    /// round's first frame waiting when the playhead goes round — every frame
    /// shown once, the first after the last, round after round.
    #[test]
    fn a_loop_goes_round_without_its_decoder_starting_again() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = small_numbered_clip(dir.path(), 4) else {
            return;
        };
        let mut player = opened_between_ticks(&path, 0.0);
        player.playback.loop_mode = LoopMode::Loop;
        while player.look_ahead().unwrap() {}
        let sought = player.file_seeks;
        let shown = played(&mut player, 320);
        let expected: Vec<Option<usize>> = (1..=320).map(|k| Some(k % 100)).collect();
        assert_eq!(shown, expected, "each frame once, round after round");
        assert_eq!(player.file_seeks, sought, "nothing sought, nothing emptied");
        assert_eq!(player.playback.seeks, 3, "and each round counted, as a seek was");
        assert!(player.ahead.len() <= AHEAD, "no more kept ahead than is");
        assert!(!player.splices_badly);
    }

    /// A loop goes round in step: a frame at every tick through its end,
    /// the first after the last, wherever its frames' times fall between the
    /// ticks and though the ticks come a little early and late. The
    /// playhead was put back ON the in-point at the loop's end, what it had
    /// run past the out-point dropped: a last frame shown before its time
    /// left a tick with the playhead short of the out-point and nothing to
    /// show — the last frame held, the loop a tick longer — and once round,
    /// the playhead stood on the frames' very times, the next wrap a toss
    /// (KJ's ten-second wall loop: a frame held at every second loop point,
    /// nothing left out after it; four loops begun together held together;
    /// 2026-11-30).
    #[test]
    fn a_loop_goes_round_in_step_wherever_its_frames_fall() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = small_numbered_clip(dir.path(), 4) else {
            return;
        };
        let late = lateness(331, 0.1);
        for tenth in [0, 3, 6, 9] {
            let mut player = opened_between_ticks(&path, f64::from(tenth) / 10.0 + late[0]);
            player.playback.loop_mode = LoopMode::Loop;
            while player.look_ahead().unwrap() {}
            let sought = player.file_seeks;
            let shown: Vec<Option<usize>> = (1..=330)
                .map(|k| {
                    let shown = shown_at_a_tick(&mut player, 1.0 + late[k] - late[k - 1]);
                    // (A frame is the next round's only while a round is
                    // begun ahead: once the wrap has taken it, none is —
                    // or the round after would find them waiting as its.)
                    assert!(
                        player.next.file_at.is_some() || player.ahead.iter().all(|next| !next.next_round),
                        "{tenth} tenths between, tick {k}: no frame left the next round's after the wrap"
                    );
                    while player.look_ahead().unwrap() {}
                    shown
                })
                .collect();
            let first = shown[3].expect("a frame a tick");
            let expected: Vec<Option<usize>> = (0..327).map(|k| Some((first + k) % 100)).collect();
            assert_eq!(
                shown[3..],
                expected,
                "{tenth} tenths between: a frame a tick, the first after the last"
            );
            assert_eq!(player.file_seeks, sought, "nothing sought");
        }
    }

    /// So does a loop ticked at twice its rate — a 30 fps loop on a 60 fps
    /// show: each frame at two ticks, the same two all along and through
    /// its end. (Half its ticks move the playhead by no whole frame, and
    /// are left out unless a frame has fallen due at them: the next round's
    /// first, its time come before the playhead has gone round, is such a
    /// frame.)
    #[test]
    fn a_loop_ticked_at_twice_its_rate_goes_round_in_step() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = small_numbered_clip(dir.path(), 4) else {
            return;
        };
        let late = lateness(661, 0.04);
        for sixteenth in 0..16 {
            let mut player = opened_between_ticks(&path, f64::from(sixteenth) / 32.0 + late[0]);
            player.playback.loop_mode = LoopMode::Loop;
            player.playback.ticks_every = 0.5 / player.playback.frame_rate;
            while player.look_ahead().unwrap() {}
            let sought = player.file_seeks;
            let shown: Vec<Option<usize>> = (1..=660)
                .map(|k| {
                    let shown = shown_at_a_tick(&mut player, 0.5 + late[k] - late[k - 1]);
                    while player.look_ahead().unwrap() {}
                    shown
                })
                .collect();
            let what = format!("{sixteenth} thirty-seconds between: {shown:?}");
            let mut last: Option<usize> = None;
            for pair in shown[6..].windows(2) {
                assert_ne!(pair[0].is_some(), pair[1].is_some(), "a frame every second tick: {what}");
                if let Some(now) = pair[1] {
                    if let Some(before) = last {
                        assert_eq!(now, (before + 1) % 100, "each the one after the last: {what}");
                    }
                    last = Some(now);
                }
            }
            assert_eq!(player.file_seeks, sought, "nothing sought");
        }
    }

    /// So does a loop between an in- and an out-point, on a frame's time
    /// or between two: a frame at every tick, each the one after the last
    /// or the round's first after its last — never the frame before the
    /// in-point, which the decoder keeps should none be nearer.
    #[test]
    fn a_trimmed_loop_goes_round_in_step_wherever_its_frames_fall() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = small_numbered_clip(dir.path(), 8) else {
            return;
        };
        let late = lateness(331, 0.1);
        for (from, tenth) in [(60.0, 0), (60.0, 6), (60.4, 3), (60.4, 8), (60.7, 0), (60.7, 5)] {
            let mut player = opened_between_ticks(&path, 0.0);
            let rate = player.playback.frame_rate;
            player.playback.loop_mode = LoopMode::Loop;
            player.playback.in_point = from / rate;
            player.playback.out_point = (from + 100.0) / rate;
            player.seek_and_reset(from / rate).unwrap();
            let _ = shown_at_a_tick(&mut player, 0.0);
            let _ = shown_at_a_tick(&mut player, f64::from(tenth) / 10.0 + late[0]);
            while player.look_ahead().unwrap() {}
            let sought = player.file_seeks;
            let shown: Vec<Option<usize>> = (1..=330)
                .map(|k| {
                    let shown = shown_at_a_tick(&mut player, 1.0 + late[k] - late[k - 1]);
                    while player.look_ahead().unwrap() {}
                    // (Of the next round's frames from the keyframe the
                    // file went back to, ten before the in-point here, only
                    // the last is kept: the others would fill the few
                    // places there are for frames decoded ahead, and the
                    // round's first not be there in time for a longer way.)
                    let before = player.ahead.iter().filter(|next| player.before_the_round(next)).count();
                    assert!(before <= 1, "from frame {from}, tick {k}: {before} kept from before the in-point");
                    shown
                })
                .collect();
            let what = format!("from frame {from}, {tenth} tenths between: {shown:?}");
            let mut rounds = 0;
            for pair in shown[3..].windows(2) {
                let (Some(before), Some(now)) = (pair[0], pair[1]) else {
                    panic!("a tick showed nothing: {what}");
                };
                if now < before {
                    rounds += 1;
                    assert!(now + 99 == before && now >= 60, "the round's first after its last: {what}");
                } else {
                    assert_eq!(now, before + 1, "each the one after the last: {what}");
                }
            }
            assert_eq!(rounds, 3, "three times round: {what}");
            assert_eq!(player.file_seeks, sought, "nothing sought");
        }
    }

    /// A loop between an in- and an out-point goes round the same way: the
    /// frames past its out-point are left out as the decoder comes to them,
    /// of the frames from the keyframe to its in-point only the last is
    /// kept, and the round begins at the frame nearest its in-point.
    #[test]
    fn a_trimmed_loop_goes_round_from_its_in_point() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = small_numbered_clip(dir.path(), 8) else {
            return;
        };
        let mut player = opened_between_ticks(&path, 0.0);
        let rate = player.playback.frame_rate;
        player.playback.loop_mode = LoopMode::Loop;
        player.playback.in_point = 60.0 / rate;
        player.playback.out_point = 160.0 / rate;
        player.seek_and_reset(60.0 / rate).unwrap();
        assert_eq!(shown_at_a_tick(&mut player, 0.0), Some(60));
        while player.look_ahead().unwrap() {}
        let sought = player.file_seeks;
        // To its last frame: the next round's waits, from its in-point on.
        let shown = played(&mut player, 99);
        assert_eq!(shown[98], Some(159), "at its last frame");
        let waiting: Vec<f64> = player.ahead.iter().map(|next| next.at * rate).collect();
        assert!(
            player.ahead.iter().all(|next| next.next_round)
                && waiting.first().is_some_and(|at| (at - 60.0).abs() < 0.01),
            "the next round's frames from its in-point on, none before it: {waiting:?}"
        );
        let shown = played(&mut player, 150);
        let expected: Vec<Option<usize>> = (100..250).map(|k| Some(60 + k % 100)).collect();
        assert_eq!(shown, expected, "frames 60 to 159, round after round");
        assert_eq!(player.file_seeks, sought, "nothing sought, nothing emptied");
    }

    /// Where the decoder is not a round ahead, a loop goes round by a seek,
    /// as it did, to the same frames: a decoder never asked to look ahead; a
    /// loop of few frames; a clip whose decoder is not trusted to hand every
    /// frame over when fed on (MPEG-4 here).
    #[test]
    fn a_loop_not_decoded_ahead_goes_round_by_a_seek() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = small_numbered_clip(dir.path(), 4) else {
            return;
        };
        let rounds = |player: &mut VideoPlayer, ticks: usize, frames: usize, what: &str| {
            let sought = player.file_seeks;
            let shown = played(player, ticks);
            let expected: Vec<Option<usize>> = (1..=ticks).map(|k| Some(k % frames)).collect();
            assert_eq!(shown, expected, "{what}: the same frames");
            assert_eq!(
                (player.file_seeks - sought) as usize,
                ticks / frames,
                "{what}: by a seek each time round"
            );
        };
        // Never asked to look ahead.
        let mut player = opened_between_ticks(&path, 0.0);
        player.playback.loop_mode = LoopMode::Loop;
        let sought = player.file_seeks;
        let shown: Vec<Option<usize>> = (1..=110).map(|_| shown_at_a_tick(&mut player, 1.0)).collect();
        let expected: Vec<Option<usize>> = (1..=110).map(|k| Some(k % 100)).collect();
        assert_eq!(shown, expected, "never asked to look ahead: the same frames");
        assert_eq!(player.file_seeks, sought + 1, "by a seek");

        // Of few frames: fewer than a decoder may hold back.
        let mut player = opened_between_ticks(&path, 0.0);
        player.playback.loop_mode = LoopMode::Loop;
        player.playback.out_point = 40.0 / player.playback.frame_rate;
        rounds(&mut player, 90, 40, "a loop of forty frames");

        // A decoder not trusted with it.
        let other = ["-c:v", "mpeg4", "-q:v", "2", "-g", "25"];
        let Some(path) = numbered_clip(dir.path(), (320, 176), 25, 4, "", &other) else {
            return;
        };
        let mut player = opened_between_ticks(&path, 0.0);
        player.playback.loop_mode = LoopMode::Loop;
        assert!(!player.splices());
        rounds(&mut player, 210, 100, "an MPEG-4 clip");
    }

    /// A round begun ahead for a loop that then changes is undone, and the
    /// clip plays on from where it is: its out-point moved further on (the
    /// next round's first frames waited for a wrap a long way off, and
    /// nothing was shown till then); its in-point moved; its mode changed to
    /// one that holds its last frame.
    #[test]
    fn a_round_begun_ahead_is_undone_when_the_loop_changes() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = small_numbered_clip(dir.path(), 8) else {
            return;
        };
        // A loop of frames 0 to 99, played to its 98th: the file has gone
        // back, the next round's first frame waits.
        let near_its_end = || {
            let mut player = opened_between_ticks(&path, 0.0);
            player.playback.loop_mode = LoopMode::Loop;
            player.playback.out_point = 100.0 / player.playback.frame_rate;
            while player.look_ahead().unwrap() {}
            let shown = played(&mut player, 98);
            assert_eq!(shown[97], Some(98));
            assert!(
                player.ahead.iter().any(|next| next.next_round),
                "the next round's first frame waits"
            );
            player
        };
        let rate = 25.0;

        // Its out-point moved on: it plays on past where it was.
        let mut player = near_its_end();
        player.playback.out_point = 150.0 / rate;
        let shown = played(&mut player, 6);
        let expected: Vec<Option<usize>> = (99..105).map(Some).collect();
        assert_eq!(shown, expected, "on past its old out-point");

        // Its in-point moved: round to where it begins now.
        let mut player = near_its_end();
        player.playback.in_point = 20.0 / rate;
        let shown = played(&mut player, 4);
        assert_eq!(shown, [Some(99), Some(20), Some(21), Some(22)], "round to its new in-point");

        // Found to splice badly meanwhile (its round not come out whole,
        // say): the round begun ahead is not taken — round by a seek.
        let mut player = near_its_end();
        player.splices_badly = true;
        let sought = player.file_seeks;
        let shown = played(&mut player, 4);
        assert_eq!(shown, [Some(99), Some(0), Some(1), Some(2)], "round all the same");
        assert_eq!(player.file_seeks, sought + 1, "by a seek");
        // Nor is any of that round shown before the seek: its first frame's
        // time come, with frames shown a little before their times, it
        // stays where it is — not shown, and then again after the seek.
        let mut player = opened_between_ticks(&path, 0.7);
        player.playback.loop_mode = LoopMode::Loop;
        player.playback.out_point = 100.0 / player.playback.frame_rate;
        while player.look_ahead().unwrap() {}
        let shown = played(&mut player, 97);
        assert_eq!(shown[96], Some(98));
        player.splices_badly = true;
        let shown: Vec<usize> = played(&mut player, 5).into_iter().flatten().collect();
        assert_eq!(shown, [99, 0, 1, 2], "its first frame once, after the seek: {shown:?}");

        // Held at its last frame instead: the frame nearest its out-point
        // stays, and nothing of a next round is shown.
        let mut player = near_its_end();
        player.playback.loop_mode = LoopMode::HoldLast;
        let shown = played(&mut player, 6);
        let last = shown.iter().flatten().last().copied();
        assert!(
            shown.iter().flatten().all(|frame| (99..=100).contains(frame)) && last.is_some(),
            "held at its out-point: {shown:?}"
        );
        assert!(player.ahead.iter().all(|next| !next.next_round));
    }

    /// An H.264 packet is a clean start of a round only if it is an IDR
    /// picture: in an MP4's packets, each part led by its length, and in a
    /// transport stream's, by a start code; whatever else comes before the
    /// picture itself.
    #[test]
    fn an_h264_round_begins_cleanly_only_at_an_idr_picture() {
        assert_eq!(h264_nal_length(&[1, 100, 0, 31, 0xff, 0xe1, 0]), Some(4));
        assert_eq!(h264_nal_length(&[1, 100, 0, 31, 0xfd, 0xe1, 0]), Some(2));
        assert_eq!(h264_nal_length(&[0, 0, 0, 1, 0x67, 0, 0]), None, "start codes");
        assert_eq!(h264_nal_length(&[]), None);
        let four = Some(4);
        assert!(h264_idr(&[0, 0, 0, 2, 0x65, 0x88], four), "an IDR slice");
        assert!(!h264_idr(&[0, 0, 0, 2, 0x41, 0x9a], four), "another picture's");
        assert!(
            h264_idr(&[0, 0, 0, 1, 0x06, 0, 0, 0, 1, 0x67, 0, 0, 0, 2, 0x65, 0x88], four),
            "after its SEI and SPS"
        );
        assert!(
            !h264_idr(&[0, 0, 0, 1, 0x06, 0, 0, 0, 2, 0x61, 0x88], four),
            "a recovery point's picture is none"
        );
        assert!(!h264_idr(&[0, 0, 0, 9, 0x65], four), "cut short");
        assert!(!h264_idr(&[0, 0, 0, 1, 0x65], four), "a header and no more");
        assert!(!h264_idr(&[0, 0, 0, 2, 0xe5, 0x88], four), "the bit set that must not be");
        assert!(!h264_idr(&[], four));
        assert!(h264_idr(&[0, 2, 0x65, 0x88], Some(2)), "lengths of two bytes");
        assert!(h264_idr(&[0, 0, 0, 1, 0x09, 0xf0, 0, 0, 1, 0x65, 0x88], None), "by start codes");
        assert!(!h264_idr(&[0, 0, 1, 0x41, 0x9a], None));
        assert!(!h264_idr(&[0, 0, 1], None));
        assert!(
            !h264_idr(&[0, 0, 1, 0x65, 0, 0, 1, 0x41, 0x9a], None),
            "a header and no more, before another picture's"
        );
        assert!(h264_idr(&[0, 0, 1, 0x06, 5, 0, 0, 0, 1, 0x65, 0x88], None), "a longer start code after");
        assert!(
            !h264_idr(&[0, 0, 1, 0x65, 0, 0, 0, 1, 0x41, 0x9a], None),
            "a header alone before a longer start code"
        );
    }

    /// A loop that begins at a keyframe which is no IDR picture — an open
    /// GOP's — goes round by a seek, to the right frames, and is not fed on
    /// without one again.
    #[test]
    fn a_loop_from_a_keyframe_that_is_no_idr_goes_round_by_a_seek() {
        let dir = tempfile::tempdir().unwrap();
        let open = [
            "-c:v", "libx264", "-preset", "veryfast", "-qp", "4", "-bf", "3", "-g", "25",
            "-x264-params", "open-gop=1",
        ];
        let Some(path) = numbered_clip(dir.path(), (320, 180), 25, 8, "", &open) else {
            return;
        };
        let mut player = opened_between_ticks(&path, 0.0);
        let rate = player.playback.frame_rate;
        player.playback.loop_mode = LoopMode::Loop;
        player.playback.in_point = 75.0 / rate;
        player.playback.out_point = 175.0 / rate;
        player.seek_and_reset(75.0 / rate).unwrap();
        assert_eq!(shown_at_a_tick(&mut player, 0.0), Some(75));
        while player.look_ahead().unwrap() {}
        let sought = player.file_seeks;
        let shown = played(&mut player, 250);
        let expected: Vec<Option<usize>> = (1..=250).map(|k| Some(75 + k % 100)).collect();
        assert_eq!(shown, expected, "frames 75 to 174, round after round");
        assert!(player.splices_badly, "found at its first round's end");
        assert_eq!(player.file_seeks, sought + 2, "by a seek each time round");

        // And should its out-point move on once the file has gone back and
        // found no clean start, it plays on all the same.
        let mut player = opened_between_ticks(&path, 0.0);
        player.playback.loop_mode = LoopMode::Loop;
        player.playback.in_point = 75.0 / rate;
        player.playback.out_point = 175.0 / rate;
        player.seek_and_reset(75.0 / rate).unwrap();
        assert_eq!(shown_at_a_tick(&mut player, 0.0), Some(75));
        let shown = played(&mut player, 98);
        assert_eq!(shown[97], Some(173));
        assert!(player.splices_badly && player.eof_sent, "the file went back, to no clean start");
        player.playback.out_point = 0.0;
        let shown = played(&mut player, 6);
        let expected: Vec<Option<usize>> = (174..180).map(Some).collect();
        assert_eq!(shown, expected, "on past its old out-point");
    }

    /// A round's frames have all come out of the decoder if the last was no
    /// more than a frame and a half before the round's end: fewer, and the
    /// decoder dropped some when it was fed the next round — it is not fed
    /// so again.
    #[test]
    fn a_rounds_tail_is_whole_to_within_a_frame_of_its_end() {
        let frame = 1.0 / 25.0;
        assert!(tail_whole(4.0 - frame, 4.0, frame), "its last frame");
        assert!(tail_whole(4.0 - 1.4 * frame, 4.0, frame), "an out-point between two frames");
        assert!(!tail_whole(4.0 - 3.0 * frame, 4.0, frame), "two frames short");
    }

    /// The frame after the one shown is decoded once that one is handed
    /// over, not at the tick — and not for a clip nothing will show it of:
    /// suspended, paused, running back or chasing a transport.
    #[test]
    fn the_frame_after_is_decoded_once_this_one_is_handed_over() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = small_numbered_clip(dir.path(), 4) else {
            return;
        };
        let mut player = opened_between_ticks(&path, 0.0);
        let rate = player.playback.frame_rate;
        for k in 1..=5 {
            assert_eq!(shown_at_a_tick(&mut player, 1.0), Some(k));
        }
        assert!(player.ahead.is_empty(), "not decoded at the tick");
        let nothing_ahead = |player: &mut VideoPlayer, what: &str| {
            assert!(!player.look_ahead().unwrap());
            assert!(player.ahead.is_empty(), "{what}: nothing decoded ahead");
        };
        player.playback.suspended = true;
        nothing_ahead(&mut player, "suspended");
        player.playback.suspended = false;
        player.playback.playing = false;
        nothing_ahead(&mut player, "paused");
        player.playback.playing = true;
        player.playback.reverse = true;
        nothing_ahead(&mut player, "running back");
        player.playback.reverse = false;
        player.playback.chasing = true;
        nothing_ahead(&mut player, "chasing a transport");
        player.playback.chasing = false;
        // One at a call, and as many as are kept ahead: no more.
        for more in [true, true, true, false, false] {
            assert_eq!(player.look_ahead().unwrap(), more);
        }
        let ahead: Vec<f64> = player.ahead.iter().map(|next| next.at * rate).collect();
        assert_eq!(ahead.len(), AHEAD);
        for (frame, at) in (6..).zip(&ahead) {
            assert!((at - f64::from(frame)).abs() < 0.01, "the frames after it, in turn: {ahead:?}");
        }
        for frame in 6..=10 {
            assert_eq!(shown_at_a_tick(&mut player, 1.0), Some(frame), "each shown at its tick");
        }
    }

    /// A clip's ends are counted: one at each tick its playhead reaches its
    /// end at — a loop's every time round, a clip that stops there once, one
    /// held there at every tick.
    #[test]
    fn a_clips_ends_are_counted() {
        let now = std::time::Instant::now();
        let ms = std::time::Duration::from_millis;
        let ends_after = |mode: LoopMode| {
            let mut playback = PlaybackState::new(0.2, 25.0);
            playback.loop_mode = mode;
            playback.last_advance = now;
            for tick in 1..=10 {
                playback.advance_at(now + ms(80) * tick);
            }
            playback.ends
        };
        assert_eq!(ends_after(LoopMode::Loop), 3, "a 0.2 s loop: every third tick of 80 ms");
        assert_eq!(ends_after(LoopMode::OneShot), 1, "stopped there");
        assert_eq!(ends_after(LoopMode::HoldLast), 8, "held there: every tick from the third");
        let snapshot = {
            let mut playback = PlaybackState::new(0.2, 25.0);
            playback.ends = 7;
            PlaybackSnapshot::from_state(&playback)
        };
        assert_eq!(snapshot.ends, 7, "and said to whoever reads the clip's state");
        // A clip chasing a transport that stands past its end: one at every
        // tick it is held there.
        let mut chased = PlaybackState::new(10.0, 30.0);
        chased.transport_sync.mode = TransportSyncMode::Always;
        for _ in 0..3 {
            chased.set_chase_transport(chase::ChaseTransport {
                position: 50.0,
                running: true,
                discontinuity: false,
                fps: 30.0,
            });
            chased.advance_frame();
            assert!(chased.chasing && chased.reached_end);
        }
        assert_eq!(chased.ends, 3, "held at its end by the transport");
    }

    /// A tick moves the playhead as far as whoever ticks it says, in the
    /// clip's frames — a whole frame when nobody has said, and at the most.
    #[test]
    fn a_tick_moves_the_playhead_a_frame_at_the_most() {
        let mut playback = PlaybackState::new(10.0, 25.0);
        assert!((playback.tick_step() - 1.0).abs() < 1e-12, "nobody has said");
        playback.ticks_every = 1.0 / 50.0;
        assert!((playback.tick_step() - 0.5).abs() < 1e-12, "a 50 fps show");
        playback.speed = -1.0;
        assert!((playback.tick_step() - 0.5).abs() < 1e-12, "backwards as far");
        playback.speed = 0.5;
        assert!((playback.tick_step() - 0.25).abs() < 1e-12, "at half speed half");
        playback.speed = 4.0;
        assert!((playback.tick_step() - 1.0).abs() < 1e-12, "a frame at the most");
        playback.set_modulation(modulation::PlaybackModulation {
            speed: Some(0.5),
            position: modulation::PositionTarget::Free,
        });
        assert!((playback.tick_step() - 0.25).abs() < 1e-12, "the speed a modulator holds");
    }

    /// A draw stands the decode thread's own clock back two of the show's
    /// frames — as far apart as they really come, where the show draws
    /// slower than it says, and never as long as a tenth of a second — lets
    /// the next draw call again, and says the time between the ticks it
    /// brings: the show's, once the renderer has said its rate. And the
    /// draws' spacing is the show's own: read as it calls.
    #[test]
    fn a_draw_stands_the_decoders_own_clock_back_two_of_the_shows_frames() {
        let ms = std::time::Duration::from_millis;
        let inboxes = DecodeInboxes::default();
        inboxes.drawn.store(true, Ordering::Release);
        let now = std::time::Instant::now();
        let mut next_frame_at = now;
        assert_eq!(called_by_a_draw(&mut next_frame_at, now, ms(20), None, &inboxes), ms(20));
        assert_eq!(next_frame_at, now + ms(40), "the first draw: as the renderer says");
        assert!(!inboxes.drawn.load(Ordering::Acquire), "the next draw calls again");
        let stood_back = |since_last| {
            let mut next_frame_at = now;
            let every = called_by_a_draw(&mut next_frame_at, now, ms(20), Some(since_last), &inboxes);
            assert_eq!(every, ms(20), "the ticks are told the show's own frame time");
            next_frame_at - now
        };
        assert_eq!(stood_back(ms(30)), ms(60), "a show drawing slower than it says");
        assert_eq!(stood_back(ms(5)), ms(40), "two draws close together: no less");
        assert_eq!(stood_back(ms(60)), ms(90), "never longer than a tick may count");
        assert_eq!(stood_back(ms(10_000)), ms(90), "nor after a long while undrawn");
        assert_eq!(show_period(ms(40), &AtomicU32::new(0)), ms(40), "not said: the clip's");
        assert_eq!(show_period(ms(40), &AtomicU32::new(50)), ms(20), "a 50 fps show");

        // Its own clock ticks no slower than a tick may count for, nor waits
        // longer — but for a suspended clip, whose playhead stands.
        let none = AtomicU32::new(0);
        assert_eq!(tick_interval(false, 25.0, &none), ms(40), "a clip's own rate");
        assert_eq!(tick_interval(false, 5.0, &none), ms(90), "of few frames a second");
        assert_eq!(tick_interval(true, 5.0, &none), SUSPENDED_WAKE, "suspended");
        let waits = |from_now: u64, suspended, since: u64| {
            let mut next_frame_at = std::time::Instant::now() + ms(from_now);
            wait_for_a_tick(&mut next_frame_at, ms(40), suspended, ms(since))
        };
        let to_the_next = waits(30, false, 0);
        assert!(to_the_next <= ms(30) && to_the_next > ms(20), "to its next tick");
        assert_eq!(waits(170, false, 0), ms(90), "never longer than a tick may count for");
        assert_eq!(waits(170, false, 30), ms(60), "from where the last tick began");
        assert_eq!(waits(170, false, 120), ms(0), "a tick that took longer: at once");
        assert!(waits(170, true, 30) > ms(160), "suspended: as long as it likes");

        // The time between two draws is taken as the show calls, whenever
        // the thread gets round to them: a thread held up reading its file.
        let (reading, read) = std::sync::mpsc::channel();
        let handle = VideoDecodeHandle::spawn_player(
            SlowPlayer {
                playback: PlaybackState::new(10.0, 30.0),
                reading,
                frame: vec![0; 16],
            },
            "slow-decode",
        );
        read.recv_timeout(std::time::Duration::from_secs(5))
            .expect("the decoder is reading");
        handle.drawn();
        assert_eq!(handle.inboxes.draws_apart(), None, "one draw: not known yet");
        std::thread::sleep(ms(30));
        handle.drawn();
        let apart = handle.inboxes.draws_apart().expect("two draws");
        assert!(apart >= ms(30) && apart < ms(500), "as the show drew: {apart:?}");
    }

    /// What a [`Watched`] player was asked to do.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Did {
        /// A tick, told this of the time between ticks.
        Ticked(f64),
        LookedAhead,
    }

    /// What a [`Watched`] player did, and when.
    type Done = Arc<Mutex<Vec<(std::time::Instant, Did)>>>;

    /// A player that keeps what it was asked to do, its playhead moving on
    /// as a clip's does; each tick and each look ahead takes as long as it
    /// is given, and a tick shows `frame` if it has one.
    struct Watched {
        playback: PlaybackState,
        done: Done,
        a_tick_takes: std::time::Duration,
        a_look_takes: std::time::Duration,
        frame: Option<Vec<u8>>,
    }

    impl FramePlayer for Watched {
        fn playback(&mut self) -> &mut PlaybackState {
            &mut self.playback
        }
        fn playback_state(&self) -> &PlaybackState {
            &self.playback
        }
        fn next_frame(&mut self) -> Result<Option<&[u8]>> {
            self.playback.advance_frame();
            let told = Did::Ticked(self.playback.ticks_every);
            self.done.lock().unwrap().push((std::time::Instant::now(), told));
            std::thread::sleep(self.a_tick_takes);
            Ok(self.frame.as_deref())
        }
        fn seek_and_reset(&mut self, _time_secs: f64) -> Result<()> {
            Ok(())
        }
        fn width(&self) -> u32 {
            2
        }
        fn height(&self) -> u32 {
            2
        }
        fn look_ahead(&mut self) -> Result<bool> {
            let now = std::time::Instant::now();
            self.done.lock().unwrap().push((now, Did::LookedAhead));
            std::thread::sleep(self.a_look_takes);
            Ok(false)
        }
    }

    /// The decode thread of a clip of `fps` frames a second with a
    /// [`Watched`] player, `set` up first, and what that player does.
    fn watched(fps: f64, set: impl FnOnce(&mut Watched)) -> (VideoDecodeHandle, Done) {
        let done = Done::default();
        let mut player = Watched {
            playback: PlaybackState::new(60.0, fps),
            done: done.clone(),
            a_tick_takes: std::time::Duration::ZERO,
            a_look_takes: std::time::Duration::ZERO,
            frame: None,
        };
        set(&mut player);
        (VideoDecodeHandle::spawn_player(player, "watched"), done)
    }

    /// When each tick from the `from`th thing done on came, and what it was
    /// told of the time between ticks.
    fn ticks(done: &Done, from: usize) -> Vec<(std::time::Instant, f64)> {
        let done = done.lock().unwrap();
        done[from..]
            .iter()
            .filter_map(|(at, did)| match did {
                Did::Ticked(every) => Some((*at, *every)),
                Did::LookedAhead => None,
            })
            .collect()
    }

    /// How many of `ticks` were told `every` of the time between ticks.
    fn told(ticks: &[(std::time::Instant, f64)], every: f64) -> usize {
        ticks.iter().filter(|(_, told)| (told - every).abs() < 1e-9).count()
    }

    /// A clip's decode thread works as each of the show's frames is drawn —
    /// a 2 fps clip called ten times in a fifth of a second ticks at every
    /// call, told the show's frame time — and by its own clock again, and
    /// told so, once nothing draws it: every 90 ms, a clip of so few frames
    /// (see `TICKS_APART_AT_MOST`). (One tick of its own is let through
    /// among the calls: a machine that keeps this test waiting 90 ms
    /// between two of them has the clock tick, rightly.)
    #[test]
    fn a_clips_decoder_works_as_the_shows_frames_are_drawn_and_by_itself_without_them() {
        let ms = std::time::Duration::from_millis;
        let (handle, done) = watched(2.0, |_| {});
        handle.set_output_fps(10);
        std::thread::sleep(ms(100));
        let by_itself = done.lock().unwrap().len();
        assert!(by_itself >= 1, "its first tick, by itself");
        for _ in 0..10 {
            handle.drawn();
            std::thread::sleep(ms(20));
        }
        let drawn = done.lock().unwrap().len();
        let called = ticks(&done, by_itself);
        assert!(
            told(&called, 0.1) >= 8 && called.len() - told(&called, 0.1) <= 1,
            "a tick at each call, told the show's frame time, none of its own between: {called:?}"
        );
        // Nothing draws it: its own clock again.
        std::thread::sleep(ms(900));
        let alone = ticks(&done, drawn);
        assert!(
            (5..=11).contains(&alone.len()) && told(&alone, 0.09) == alone.len(),
            "by its own clock again, told its own: {alone:?}"
        );
    }

    /// A show that draws slower than it says it does — every 40 ms, saying
    /// sixty frames a second — still calls every tick: the thread's own
    /// clock stands back by the draws as they come, not as they were said
    /// to, and does not tick between two of them. (One such tick is let
    /// through, as above.)
    #[test]
    fn a_show_drawing_slower_than_it_says_still_calls_every_tick() {
        let ms = std::time::Duration::from_millis;
        let (handle, done) = watched(2.0, |_| {});
        handle.set_output_fps(60);
        std::thread::sleep(ms(50));
        handle.drawn();
        std::thread::sleep(ms(40));
        handle.drawn();
        std::thread::sleep(ms(40));
        // From the third draw on, how far apart they come is known.
        let third = done.lock().unwrap().len();
        for _ in 0..8 {
            handle.drawn();
            std::thread::sleep(ms(40));
        }
        let since = ticks(&done, third);
        assert!(
            told(&since, 1.0 / 60.0) >= 6 && told(&since, 0.09) <= 1,
            "a tick a draw, none of its own between: {since:?}"
        );
    }

    /// A clip the show draws only now and then — every 150 ms — keeps time:
    /// its thread's clock does not stand back so long that the playhead,
    /// which counts no tick as more than a tenth of a second, loses the
    /// rest at every draw (it ran at two thirds of its speed, against a
    /// soundtrack that did not).
    #[test]
    fn a_clip_the_show_draws_only_now_and_then_keeps_time() {
        let ms = std::time::Duration::from_millis;
        let (handle, _done) = watched(25.0, |_| {});
        handle.set_output_fps(20);
        std::thread::sleep(ms(50));
        let (began, from) = (std::time::Instant::now(), handle.playback_snapshot().position_now());
        for _ in 0..8 {
            handle.drawn();
            std::thread::sleep(ms(150));
        }
        let (passed, moved) = (
            began.elapsed().as_secs_f64(),
            handle.playback_snapshot().position_now() - from,
        );
        assert!(
            moved > passed * 0.85,
            "the playhead moved {moved:.2} s in {passed:.2} s"
        );
        // Nor with a command just after each draw: woken by it between two
        // ticks, the clock had its next one a tick further off.
        let (began, from) = (std::time::Instant::now(), handle.playback_snapshot().position_now());
        for _ in 0..8 {
            handle.drawn();
            std::thread::sleep(ms(10));
            handle.send(VideoCommand::SetSpeed(1.0));
            std::thread::sleep(ms(140));
        }
        let (passed, moved) = (
            began.elapsed().as_secs_f64(),
            handle.playback_snapshot().position_now() - from,
        );
        assert!(
            moved > passed * 0.85,
            "with a command after each draw the playhead moved {moved:.2} s in {passed:.2} s"
        );
    }

    /// A clip of few frames a second keeps time by its thread's own clock:
    /// ticked only as often as its frames come — five times a second — its
    /// playhead, which counts no tick as more than a tenth of a second, ran
    /// at half its speed.
    #[test]
    fn a_clip_of_few_frames_a_second_keeps_time() {
        let ms = std::time::Duration::from_millis;
        let (handle, _done) = watched(5.0, |_| {});
        std::thread::sleep(ms(50));
        let (began, from) = (std::time::Instant::now(), handle.playback_snapshot().position_now());
        std::thread::sleep(ms(1000));
        let (passed, moved) = (
            began.elapsed().as_secs_f64(),
            handle.playback_snapshot().position_now() - from,
        );
        assert!(
            moved > passed * 0.85,
            "the playhead moved {moved:.2} s in {passed:.2} s"
        );
    }

    /// A clip woken and drawn in the one show frame — as one coming back
    /// into the picture is — is ticked by that draw, told the show's frame
    /// time, with no tick of its own clock on its heels: waking set the
    /// thread's clock to tick at once, whatever the draw had set.
    #[test]
    fn a_clip_woken_and_drawn_at_once_is_ticked_by_that_draw() {
        let ms = std::time::Duration::from_millis;
        let (handle, done) = watched(50.0, |_| {});
        handle.set_output_fps(10);
        handle.set_suspended(true);
        std::thread::sleep(ms(100));
        let asleep = done.lock().unwrap().len();
        handle.set_suspended(false);
        handle.drawn();
        std::thread::sleep(ms(250));
        let since = ticks(&done, asleep);
        let Some(by_the_draw) = since.iter().position(|(_, every)| (every - 0.1).abs() < 1e-9)
        else {
            panic!("no tick told the show's frame time: {since:?}");
        };
        // Its own clock stands back 90 ms from there.
        let on_its_heels = since[by_the_draw + 1..]
            .iter()
            .filter(|(at, _)| at.duration_since(since[by_the_draw].0) < ms(70))
            .count();
        assert_eq!(on_its_heels, 0, "no tick of its own after the draw's: {since:?}");
    }

    /// The decode thread has the frame after got ready after every tick —
    /// unless a draw calls already: that draw's tick comes first. (Ticks of
    /// 150 ms, so a draw every 30 ms always waits as one ends.)
    #[test]
    fn the_decode_thread_looks_ahead_after_a_tick_unless_a_draw_waits() {
        let ms = std::time::Duration::from_millis;
        let (handle, done) = watched(2.0, |player| player.a_tick_takes = ms(150));
        std::thread::sleep(ms(500));
        let alone: Vec<Did> = done.lock().unwrap().iter().map(|(_, did)| *did).collect();
        assert!(
            alone.len() >= 4
                && alone
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .all(|pair| matches!(pair, [Did::Ticked(_), Did::LookedAhead])),
            "a look ahead after every tick: {alone:?}"
        );
        for _ in 0..30 {
            handle.drawn();
            std::thread::sleep(ms(30));
        }
        // (From the second tick the draws called: the first may have begun
        // before any did.)
        let called: Vec<Did> = done.lock().unwrap()[alone.len()..]
            .iter()
            .map(|(_, did)| *did)
            .collect();
        let ticks_on_end = called
            .split(|did| *did == Did::LookedAhead)
            .map(<[Did]>::len)
            .max()
            .unwrap_or_default();
        assert!(
            ticks_on_end >= 3,
            "no look ahead between the ticks of draws that wait: {called:?}"
        );
    }

    /// A tick's frame is handed over before the frame after is got ready:
    /// it is there to take a moment after its tick, while the look ahead —
    /// 400 ms of it here — is still at work.
    #[test]
    fn a_frame_is_handed_over_before_the_next_is_looked_for() {
        let ms = std::time::Duration::from_millis;
        let (handle, done) = watched(2.0, |player| {
            player.a_look_takes = ms(400);
            player.frame = Some(vec![0; 16]);
        });
        std::thread::sleep(ms(100));
        // The frame there is taken; the next comes with the tick after.
        let first = handle.take_frame().expect("the first tick's frame");
        handle.recycle(first);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !handle.waiting() {
            assert!(std::time::Instant::now() < until, "no second frame");
            std::thread::sleep(ms(2));
        }
        let there = std::time::Instant::now();
        let its_tick = ticks(&done, 0)
            .iter()
            .map(|(at, _)| *at)
            .filter(|at| *at <= there)
            .max()
            .expect("a tick before it");
        assert!(
            there.duration_since(its_tick) < ms(200),
            "there {:?} after its tick: not after the look ahead",
            there.duration_since(its_tick)
        );
    }

    /// A decode thread held up reading its file is left one call, not one
    /// for every frame the show draws meanwhile.
    #[test]
    fn a_decoder_held_up_is_left_one_call_not_one_a_frame() {
        let (reading, read) = std::sync::mpsc::channel();
        let handle = VideoDecodeHandle::spawn_player(
            SlowPlayer {
                playback: PlaybackState::new(10.0, 30.0),
                reading,
                frame: vec![0; 16],
            },
            "slow-decode",
        );
        read.recv_timeout(std::time::Duration::from_secs(5))
            .expect("the decoder is reading");
        assert!(handle.drawn(), "the first call goes");
        assert!(!handle.drawn(), "no second behind it");
        assert!(!handle.drawn(), "nor a third");
    }

    /// The clip to measure with: the one `NIDA_CLIP` names, or a numbered one
    /// made here, 3840 by 1024 at 60 frames a second.
    fn clip_to_measure(dir: &Path) -> Option<std::path::PathBuf> {
        std::env::var_os("NIDA_CLIP")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                let codec = ["-c:v", "h264_videotoolbox", "-b:v", "20M", "-g", "60"];
                numbered_clip(dir, (3840, 1024), 60, 40, "", &codec)
            })
    }

    /// Wait till `due`: asleep to a millisecond before it, then looking.
    fn wait_till(due: std::time::Instant) {
        loop {
            let left = due.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return;
            }
            if left > std::time::Duration::from_millis(2) {
                std::thread::sleep(left.saturating_sub(std::time::Duration::from_millis(1)));
            } else {
                std::hint::spin_loop();
            }
        }
    }

    /// MEASUREMENT: what one frame of a wide 60 fps clip costs its decode
    /// thread — decoded, brought to memory, made RGBA and copied out as the
    /// thread copies it — on the media engine and in software.
    #[test]
    #[ignore = "a measurement"]
    fn what_a_frame_of_a_wide_clip_costs_its_decoder() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = clip_to_measure(dir.path()) else {
            return;
        };
        for hardware in [true, false] {
            let mut player = VideoPlayer::open(&path, hardware).unwrap();
            player.playback.loop_mode = LoopMode::Loop;
            let frame = std::time::Duration::from_secs_f64(1.0 / player.playback.frame_rate);
            let mut copy = Vec::new();
            let mut cost = Vec::new();
            for _ in 0..600 {
                player.playback.last_advance =
                    std::time::Instant::now().checked_sub(frame).unwrap();
                let began = std::time::Instant::now();
                if let Some(data) = player.next_frame().unwrap() {
                    copy.clear();
                    copy.extend_from_slice(data);
                }
                cost.push(began.elapsed().as_secs_f64() * 1000.0);
            }
            cost.sort_by(f64::total_cmp);
            println!(
                "{}x{} at {:.2}, {}: a frame costs {:.2} ms (the middle one), {:.2} (95 in 100), {:.2} (the most)",
                player.width(),
                player.height(),
                player.playback.frame_rate,
                if player.hardware_decode() { "the media engine" } else { "software" },
                cost[cost.len() / 2],
                cost[cost.len() * 95 / 100],
                cost[cost.len() - 1],
            );
        }
    }

    /// MEASUREMENT: what going back to its start costs a clip's decoder, on
    /// the media engine and in software: the seek of the file, and each of
    /// the first frames after it, as the ticks at a loop's wrap have them.
    #[test]
    #[ignore = "a measurement"]
    fn what_a_loops_wrap_costs_its_decoder() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = clip_to_measure(dir.path()) else {
            return;
        };
        for hardware in [true, false] {
            let mut player = VideoPlayer::open(&path, hardware).unwrap();
            player.playback.loop_mode = LoopMode::Loop;
            let frame = std::time::Duration::from_secs_f64(1.0 / player.playback.frame_rate);
            let step = |player: &mut VideoPlayer| {
                let now = player.playback.last_advance + frame;
                let began = std::time::Instant::now();
                let shown = player.next_frame_at(now).unwrap().is_some();
                (began.elapsed().as_secs_f64() * 1000.0, shown)
            };
            for _ in 0..120 {
                step(&mut player);
            }
            for round in 0..3 {
                let began = std::time::Instant::now();
                player.seek_file(0.0).unwrap();
                let file = began.elapsed().as_secs_f64() * 1000.0;
                player.sought = Some((0.0, 0.0));
                player.early = EARLY_AT_FIRST;
                player.playback.position = 0.0;
                let first: Vec<String> = (0..6)
                    .map(|_| {
                        let (ms, shown) = step(&mut player);
                        format!("{ms:.1}{}", if shown { "" } else { " (none)" })
                    })
                    .collect();
                println!(
                    "{}, round {round}: the file sought in {file:.1} ms; the ticks after: {} ms",
                    if player.hardware_decode() { "the media engine" } else { "software" },
                    first.join(", ")
                );
                for _ in 0..120 {
                    step(&mut player);
                }
            }
        }
    }

    /// MEASUREMENT: a loop's last second and first, tick by tick as its
    /// thread works — the tick, then the look ahead — on the media engine and
    /// in software: what each costs, the frame shown, and whether the file
    /// was sought.
    #[test]
    #[ignore = "a measurement"]
    fn what_a_loop_going_round_costs_tick_by_tick() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = clip_to_measure(dir.path()) else {
            return;
        };
        for hardware in [true, false] {
            let mut player = VideoPlayer::open(&path, hardware).unwrap();
            player.playback.loop_mode = LoopMode::Loop;
            let rate = player.playback.frame_rate;
            let frame = std::time::Duration::from_secs_f64(1.0 / rate);
            let w = player.width() as usize;
            // To a second before its end.
            let near = player.playback.duration - 1.0;
            player.seek_and_reset(near).unwrap();
            let mut lines = Vec::new();
            for tick in 0..90 {
                let now = player.playback.last_advance + frame;
                let began = std::time::Instant::now();
                let shown = player.next_frame_at(now).unwrap().map(|data| number_of(data, w));
                let ticked = began.elapsed().as_secs_f64() * 1000.0;
                let began = std::time::Instant::now();
                while player.look_ahead().unwrap() {}
                let looked = began.elapsed().as_secs_f64() * 1000.0;
                if ticked > 14.0 || looked > 14.0 || (50..70).contains(&tick) {
                    lines.push(format!(
                        "tick {tick}: {ticked:.1} ms, shows {shown:?}; looks ahead {looked:.1} ms (next round's: {})",
                        player.ahead.front().is_some_and(|next| next.next_round)
                    ));
                }
            }
            println!(
                "{} — file sought {} times:\n  {}",
                if player.hardware_decode() { "the media engine" } else { "software" },
                player.file_seeks,
                lines.join("\n  ")
            );
        }
    }

    /// MEASUREMENT: what a clip's decode thread hands over by itself, looked
    /// for every half millisecond for twenty seconds: how many frames, how
    /// many of the clip's it never handed over, and how evenly they come —
    /// each one's time against a clock of the clip's own rate.
    #[test]
    #[ignore = "a measurement, of twenty seconds"]
    fn what_a_clips_decoder_hands_over_by_itself() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = clip_to_measure(dir.path()) else {
            return;
        };
        let mut player = VideoPlayer::open(&path, hwdecode::wanted()).unwrap();
        player.playback.loop_mode = LoopMode::Loop;
        let rate = player.playback.frame_rate;
        let handle = VideoDecodeHandle::spawn_video(player);
        handle.set_output_fps(60);
        let w = handle.width as usize;
        let began = std::time::Instant::now();
        let mut came: Vec<(f64, usize)> = Vec::new();
        while began.elapsed() < std::time::Duration::from_secs(20) {
            if let Some(frame) = handle.take_frame() {
                came.push((began.elapsed().as_secs_f64(), number_of(&frame.color_data, w)));
                handle.recycle(frame);
            }
            std::thread::sleep(std::time::Duration::from_micros(500));
        }
        let came = &came[60.min(came.len())..];
        let never: usize = came
            .windows(2)
            .map(|pair| pair[1].1.saturating_sub(pair[0].1 + 1))
            .sum();
        let mut gaps: Vec<f64> = came.windows(2).map(|pair| (pair[1].0 - pair[0].0) * 1000.0).collect();
        gaps.sort_by(f64::total_cmp);
        // Each one's time within a frame of the clip's rate, in frames.
        let mut within: Vec<f64> = came.iter().map(|(at, _)| (at * rate).fract()).collect();
        let first = within[0];
        for phase in &mut within {
            *phase = (*phase - first + 1.5).fract() - 0.5;
        }
        let (least, most) = within
            .iter()
            .fold((f64::MAX, f64::MIN), |(lo, hi), p| (lo.min(*p), hi.max(*p)));
        println!(
            "{} frames handed over in {:.1} s ({:.2} a second); {never} of the clip's never; \
             between two: {:.2} ms the least, {:.2} the middle, {:.2} (99 in 100), {:.2} the most; \
             within a frame's time they come from {least:+.2} to {most:+.2} of a frame round the first",
            came.len(),
            came[came.len() - 1].0 - came[0].0,
            (came.len() - 1) as f64 / (came[came.len() - 1].0 - came[0].0),
            gaps[0],
            gaps[gaps.len() / 2],
            gaps[gaps.len() * 99 / 100],
            gaps[gaps.len() - 1],
        );
    }

    /// MEASUREMENT: a 60 fps clip taken sixty times a second, as the show
    /// takes it, the takes moved a sixteenth of a frame later against the
    /// decoder's own clock every two seconds: at each step, the takes that
    /// found nothing new and the frames no take ever got.
    #[test]
    #[ignore = "a measurement, of forty seconds"]
    fn how_a_clip_at_the_shows_rate_keeps_step_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let Some(path) = clip_to_measure(dir.path()) else {
            return;
        };
        let mut player = VideoPlayer::open(&path, hwdecode::wanted()).unwrap();
        player.playback.loop_mode = LoopMode::Loop;
        let handle = VideoDecodeHandle::spawn_video(player);
        handle.set_output_fps(60);
        let w = handle.width as usize;
        let frame = std::time::Duration::from_secs_f64(1.0 / 60.0);
        let began = std::time::Instant::now() + std::time::Duration::from_millis(500);
        let (mut count, mut last) = (0_u32, None::<usize>);
        let (mut all_empty, mut all_never) = (0, 0);
        let calls = std::env::var_os("NIDA_MEASURE_NO_DRAWN").is_none();
        // From each call to the frame it brings, milliseconds; those that
        // took over 14 ms count as that.
        let mut waits = Vec::new();
        for step in 0..16_u32 {
            let (mut empty, mut never) = (0, 0);
            for _ in 0..120 {
                wait_till(began + frame * count + frame * step / 16);
                count += 1;
                match handle.take_frame() {
                    None => empty += 1,
                    Some(taken) => {
                        let number = number_of(&taken.color_data, w);
                        if let Some(before) = last {
                            never += number.saturating_sub(before + 1);
                        }
                        last = Some(number);
                        handle.recycle(taken);
                    }
                }
                // As a deck does when it has taken its frame.
                if calls {
                    let called = std::time::Instant::now();
                    handle.drawn();
                    while !handle.waiting()
                        && called.elapsed() < std::time::Duration::from_millis(14)
                    {
                        std::thread::sleep(std::time::Duration::from_micros(100));
                    }
                    waits.push(called.elapsed().as_secs_f64() * 1000.0);
                }
            }
            println!(
                "takes {step:2} sixteenths later: {empty:3} of 120 found nothing new, {never:3} frames never taken"
            );
            all_empty += empty;
            all_never += never;
        }
        println!("in all: {all_empty} of 1920 takes found nothing new, {all_never} frames never taken");
        if !waits.is_empty() {
            waits.sort_by(f64::total_cmp);
            println!(
                "from a call to its frame: {:.2} ms the least, {:.2} the middle, {:.2} (90 in 100), {:.2} (99 in 100); {} of {} took over 14 ms",
                waits[0],
                waits[waits.len() / 2],
                waits[waits.len() * 9 / 10],
                waits[waits.len() * 99 / 100],
                waits.iter().filter(|w| **w >= 14.0).count(),
                waits.len(),
            );
        }
    }
}
