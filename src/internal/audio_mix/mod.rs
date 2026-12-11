//! The audio mixer: sources on strips, sent to buses, buses to devices and to
//! recordings and streams — the vMix model.
//!
//! - A **source** is a video deck's soundtrack or a capture device (a
//!   microphone, a USB mixer's return). Each has a fader, a mute and a send to
//!   every bus.
//! - A **bus** sums what is sent to it and has its own fader, mute and delay.
//!   It plays on a sound device (the Mac's output, HDMI into a switcher, a USB
//!   interface into the desk) and any recording or stream can take it.
//! - A clip has **Audio Auto**, as in vMix: its sound switches on as it goes
//!   on air (on Main, or on a bus's Program) and off as it leaves, fading
//!   with the picture during a fade. The switch is the strip's own On button,
//!   so the operator can still turn a clip on or off by hand in between. It
//!   is on for every new clip.
//!
//! Mixing runs on its own thread every 10 ms at 48 kHz stereo (see
//! [`core`]). Settings live in [`AudioMixConfig`], saved in the stage file with
//! the rest of the venue's routing; the thread only ever sees a copy.

mod apps;
#[cfg(target_os = "macos")]
mod au_editor;
#[cfg(target_os = "macos")]
mod au_host;
mod clip;
mod core;
mod device;
mod dsp;
mod dynamics;
mod echo;
mod insert;
mod live;
mod outputs;
mod plugins;
pub mod reader;

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use self::core::{Bus, EchoPath, Feed, InputFeed, MixCore, OutputRing, RoomSound, Source};
pub use self::core::{BusTap, BLOCK_FRAMES, MAX_DELAY_MS, SAMPLE_RATE};
pub use clip::{ClipAudio, ClipAudioShared};
pub use dsp::{
    CompressorConfig, DeEsserConfig, EqBandConfig, EqConfig, GateConfig, LevelerConfig, LimiterConfig,
    LoudnessSnapshot, LowCutConfig,
};
pub use dynamics::DynamicsSnapshot;
pub use plugins::{component_codes, AudioEffect};
use reader::{db_to_gain, gain_to_db};

// ── Persisted configuration ─────────────────────────────────────────

/// One audio bus as saved.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct AudioBusConfig {
    #[serde(default)]
    pub compressor: CompressorConfig,
    /// Its limiter: on, at −1 dBFS, unless switched off — shows saved before
    /// it get it too.
    #[serde(default)]
    pub limiter: LimiterConfig,
    pub uuid: String,
    pub name: String,
    /// Fader, in dB (-96 is off).
    #[serde(default)]
    pub gain_db: f32,
    #[serde(default)]
    pub muted: bool,
    /// Delay in milliseconds, to line the sound up with a late picture.
    #[serde(default)]
    pub delay_ms: f32,
    /// Sound device the bus plays on, by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// First output channel of the pair it plays on (0 = outputs 1-2).
    #[serde(default)]
    pub first_channel: u16,
    /// Played live: the mics on its own sound device mixed inside that
    /// device, about 7 ms from mic to speakers — for the room's speakers and
    /// monitors; the rest of the bus at the usual delay (see `live`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub live: bool,
    /// Played live, the device's buffer in frames a call: one of
    /// [`LIVE_FRAMES`]; `None` is 64 (1.3 ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_frames: Option<u32>,
    /// An Audio Unit effect first in its processing, before its compressor
    /// and limiter. The bus plays 20 ms later with one (its own thread
    /// renders it; see `insert`). Not on a live bus.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub insert: Option<AudioInsertConfig>,
    /// A monitor mix: sources reach it before their faders (unless a send
    /// says otherwise), so riding a fader for the room leaves the stage's
    /// mix as it is. Their mute, On and fades still count.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pre_fader: bool,
    /// Echo removal, for a call's bus: the bus the room's speakers play, by
    /// UUID. The microphones sent here arrive with what that bus plays from
    /// everything but microphones (the call, clips, other apps) taken out,
    /// so a guest does not hear themselves come back from the room (see
    /// `echo`). Other buses get the microphones as they are. Not on a live
    /// bus.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub echo_room: Option<String>,
}

/// Where a send takes its source: as its bus does, or before or after the
/// source's fader whatever the bus.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SendMode {
    #[default]
    Inherit,
    Pre,
    Post,
}

/// A send's own settings, kept while it is off.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
#[serde(default)]
pub struct SendConfig {
    /// Its level, −96 (silent) to +10 dB.
    pub gain_db: f32,
    pub mode: SendMode,
}

impl Default for SendConfig {
    fn default() -> Self {
        Self {
            gain_db: 0.0,
            mode: SendMode::Inherit,
        }
    }
}

impl SendConfig {
    /// # Errors
    /// Returns an error for a level not finite or out of −96…+10 dB.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.gain_db.is_finite() && (-96.0..=10.0).contains(&self.gain_db) {
            Ok(())
        } else {
            Err("A send's level is −96 to +10 dB")
        }
    }

    /// Before its source's fader, on a bus that is (`pre_fader`) or not.
    pub fn pre(&self, pre_fader: bool) -> bool {
        match self.mode {
            SendMode::Inherit => pre_fader,
            SendMode::Pre => true,
            SendMode::Post => false,
        }
    }
}

/// A bus's Audio Unit insert, as saved.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct AudioInsertConfig {
    /// The effect, as `type:subtype:manufacturer` codes ("aufx:lpas:appl";
    /// see `audio_mix.effects`).
    pub component: String,
    /// Its name when chosen: what a Mac without it shows.
    pub name: String,
    /// Bypassed: it still runs, the bus is heard without it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bypass: bool,
    /// Its own settings, as set in its window: the plug-in's document
    /// state, a binary property list in base64 — read from it every 2 s
    /// while it plays, and given back to it when it is next made. Kept as
    /// it is for a Mac without the plug-in.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "shared_text",
        deserialize_with = "shared_text_from"
    )]
    #[schema(value_type = Option<String>)]
    pub settings: Option<Arc<str>>,
}

/// Shared text, written as text: copied into every snapshot by a count.
#[allow(clippy::ref_option)] // The signature serde's `serialize_with` takes.
fn shared_text<S: serde::Serializer>(text: &Option<Arc<str>>, s: S) -> Result<S::Ok, S::Error> {
    match text {
        Some(text) => s.serialize_some(&**text),
        None => s.serialize_none(),
    }
}

fn shared_text_from<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Arc<str>>, D::Error> {
    <Option<String> as serde::Deserialize>::deserialize(d).map(|text| text.map(Arc::from))
}

/// A bus's insert as it runs.
#[derive(Debug, Clone, PartialEq, serde::Serialize, utoipa::ToSchema)]
pub struct AudioInsertStatus {
    /// "loading", "playing", "bypassed" or "failed" (the bus is heard
    /// without it).
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// Blocks heard without it because it was late.
    pub late_blocks: u64,
    /// How much later the bus plays with it, ms: 20 for the handoff to its
    /// thread, and the plug-in's own (a look-ahead, a voice isolator's)
    /// once it is loaded. Count it in the bus's delay to line sound up with
    /// the picture.
    pub latency_ms: f32,
}

/// The buffers a live bus offers, frames a call at 48 kHz: 0.7, 1.3, 2.7
/// and 5.3 ms. Smaller is sooner, and asks more of the Mac.
pub const LIVE_FRAMES: [u32; 4] = [32, 64, 128, 256];

/// A live bus's buffer as set, or 64.
fn live_frames_of(bus: &AudioBusConfig) -> u32 {
    bus.live_frames.filter(|f| LIVE_FRAMES.contains(f)).unwrap_or(64)
}

/// The buffer each live bus plays at: the smallest set among the live
/// buses on its device. A device has one buffer for all its streams — its
/// inputs too — and the last stream opened set it for every other: a second
/// live bus at 256 put the first, set to 64, at 256 unawares.
fn live_frames_shared(buses: &[AudioBusConfig]) -> HashMap<String, u32> {
    let mut by_device: HashMap<&str, u32> = HashMap::new();
    for bus in buses.iter().filter(|b| b.live) {
        if let Some(device) = bus.device.as_deref() {
            let frames = by_device.entry(device).or_insert(u32::MAX);
            *frames = (*frames).min(live_frames_of(bus));
        }
    }
    buses
        .iter()
        .filter(|b| b.live)
        .filter_map(|b| {
            let device = b.device.as_deref()?;
            Some((b.uuid.clone(), by_device[device]))
        })
        .collect()
}

impl AudioBusConfig {
    /// A new bus at unity, going nowhere.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            uuid: crate::deck::generate_short_uuid(),
            name: name.into(),
            gain_db: 0.0,
            muted: false,
            delay_ms: 0.0,
            device: None,
            first_channel: 0,
            compressor: CompressorConfig::default(),
            limiter: LimiterConfig::default(),
            live: false,
            live_frames: None,
            insert: None,
            pre_fader: false,
            echo_room: None,
        }
    }
}

/// A capture device used as a source.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct AudioInputConfig {
    pub uuid: String,
    pub name: String,
    /// Input device, by name.
    pub device: String,
    /// Device channel for the left side (0-based).
    pub left: u16,
    /// Device channel for the right side; the same as `left` for a mono mic.
    pub right: u16,
    /// The input whose sound this is — a camera or capture card's — by deck
    /// UUID: Audio Auto switches it with that picture, as a clip's
    /// soundtrack is switched with its clip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deck: Option<String>,
    /// The app whose sound this is, by bundle ID — a Zoom or Teams call's,
    /// taken straight from the app (see [`crate::audio::app_sound`]);
    /// `device` is then its tap's device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
}

/// [`AudioStripConfig::follow`] naming Main. Bus UUIDs are hex, so this
/// cannot collide with one.
pub const FOLLOW_MAIN: &str = "main";

/// A source strip's settings, keyed by the source's UUID (the deck's, for a
/// clip).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
#[serde(from = "StripOnDisk")]
pub struct AudioStripConfig {
    #[serde(default)]
    pub compressor: CompressorConfig,
    #[serde(default)]
    pub low_cut: LowCutConfig,
    /// Its gate: off unless set (shows saved before it have none).
    #[serde(default)]
    pub gate: GateConfig,
    /// Its EQ: off and flat unless set.
    #[serde(default)]
    pub eq: EqConfig,
    /// Its de-esser: off unless set.
    #[serde(default)]
    pub de_esser: DeEsserConfig,
    #[serde(default)]
    pub leveler: LevelerConfig,
    pub uuid: String,
    #[serde(default)]
    pub gain_db: f32,
    /// Off: the strip's On button out. Audio Auto presses it.
    #[serde(default)]
    pub muted: bool,
    /// Audio buses this source is sent to, by UUID.
    #[serde(default)]
    pub sends: Vec<String>,
    /// Each send's level and point, by bus UUID — kept while the send is
    /// off; none, a send at unity as its bus takes it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub send_settings: BTreeMap<String, SendConfig>,
    /// Buses it has been sent to, by UUID: on a live bus it stays among the
    /// bus's mics while its send is off (see `AudioEngine::live_direct`) —
    /// set by turning a send on or off, never by its level.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sent_before: Vec<String>,
    /// Audio Auto: switched on as it goes on air, off as it leaves.
    #[serde(default)]
    pub auto: bool,
    /// Where on air counts for Audio Auto: a video bus by UUID,
    /// [`FOLLOW_MAIN`], or `None` for Main and every bus.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow: Option<String>,
    /// Left–right balance, -1 (left only) to 1 (right only).
    #[serde(default)]
    pub balance: f32,
    /// How long its sound is held back, in milliseconds: a microphone's, to
    /// meet the picture of a camera that arrives later (see
    /// `core::Source::delay_ms`). Left out of the show while 0.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub delay_ms: f32,
    /// For a live source's own strip ([`live_strip_uuid`]): the layers that
    /// showed the source while the strip was last in use. What the strip is
    /// — On, soloed — is theirs, as it was a layer's own when every layer
    /// had a strip: at a load it is a running source's at once if one of
    /// these layers shows it, and another input's otherwise (see
    /// `AudioEngine::load`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layers: Vec<String>,
}

/// Saved send settings with a level out of range: that send at unity.
fn sanitized_sends(settings: BTreeMap<String, SendConfig>) -> BTreeMap<String, SendConfig> {
    settings
        .into_iter()
        .map(|(bus, s)| {
            let s = if s.validate().is_ok() {
                s
            } else {
                SendConfig { gain_db: 0.0, ..s }
            };
            (bus, s)
        })
        .collect()
}

impl AudioStripConfig {
    /// The strip a live source's sound starts with: off till it goes on
    /// air (or is switched on, without Audio Auto), sent to `sends`.
    fn new_live(uuid: String, sends: Vec<String>, auto: bool, layers: Vec<String>) -> Self {
        Self {
            compressor: CompressorConfig::default(),
            low_cut: LowCutConfig::default(),
            gate: GateConfig::default(),
            eq: EqConfig::default(),
            de_esser: DeEsserConfig::default(),
            leveler: LevelerConfig::default(),
            uuid,
            gain_db: 0.0,
            muted: true,
            sends,
            send_settings: BTreeMap::new(),
            sent_before: Vec::new(),
            auto,
            follow: None,
            balance: 0.0,
            delay_ms: 0.0,
            layers,
        }
    }

    /// Whether it is a copy of a source's strip written for a Nida from
    /// before strips were the sources' own (`AudioEngine::config_for_saving`):
    /// under a layer's UUID, naming its source in `layers`.
    fn is_a_copy(&self) -> bool {
        self.layers.iter().any(|of| is_source_strip(of))
    }

    /// Its send to `bus`, as the mix plays it: level and point.
    pub fn send_to(&self, bus: &AudioBusConfig) -> core::Send {
        let s = self.send_settings.get(&bus.uuid).copied().unwrap_or_default();
        core::Send {
            bus: bus.uuid.clone(),
            gain: db_to_gain(s.gain_db),
            pre: s.pre(bus.pre_fader),
        }
    }

    /// Its processing, as the mixer's chain and a live callback take it.
    pub fn processing(&self) -> dynamics::SourceSettings {
        dynamics::SourceSettings {
            low_cut: self.low_cut,
            gate: self.gate,
            eq: self.eq,
            de_esser: self.de_esser,
            leveler: self.leveler,
            compressor: self.compressor,
        }
    }
}

#[allow(clippy::trivially_copy_pass_by_ref)] // The signature serde's `skip_serializing_if` takes.
fn is_zero(ms: &f32) -> bool {
    *ms == 0.0
}

/// A strip as saved, by this build or an older one. Before Audio Auto a
/// clip "followed" a video bus — heard only on air there — and `follow: None`
/// meant heard all the time; that becomes Audio Auto on, on air anywhere.
#[derive(serde::Deserialize)]
struct StripOnDisk {
    #[serde(default)]
    compressor: CompressorConfig,
    #[serde(default)]
    low_cut: LowCutConfig,
    #[serde(default)]
    gate: GateConfig,
    #[serde(default)]
    eq: EqConfig,
    #[serde(default)]
    de_esser: DeEsserConfig,
    #[serde(default)]
    leveler: LevelerConfig,
    uuid: String,
    #[serde(default)]
    gain_db: f32,
    #[serde(default)]
    muted: bool,
    #[serde(default)]
    sends: Vec<String>,
    #[serde(default)]
    send_settings: BTreeMap<String, SendConfig>,
    #[serde(default)]
    sent_before: Vec<String>,
    #[serde(default)]
    auto: Option<bool>,
    #[serde(default)]
    follow: Option<String>,
    #[serde(default)]
    balance: f32,
    #[serde(default)]
    delay_ms: f32,
    #[serde(default)]
    layers: Vec<String>,
}

impl From<StripOnDisk> for AudioStripConfig {
    fn from(s: StripOnDisk) -> Self {
        let (auto, follow) = match s.auto {
            Some(auto) => (auto, s.follow),
            None => (s.follow.is_some(), None),
        };
        Self {
            uuid: s.uuid,
            compressor: s.compressor.sanitized(),
            low_cut: s.low_cut.sanitized(),
            gate: s.gate.sanitized(),
            eq: s.eq.sanitized(),
            de_esser: s.de_esser.sanitized(),
            leveler: s.leveler.sanitized(),
            gain_db: s.gain_db,
            muted: s.muted,
            sends: s.sends,
            send_settings: sanitized_sends(s.send_settings),
            sent_before: s.sent_before,
            auto,
            follow,
            balance: s.balance,
            delay_ms: s.delay_ms,
            layers: s.layers,
        }
    }
}

/// Everything about the mixer that is saved.
#[derive(
    Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
pub struct AudioMixConfig {
    #[serde(default)]
    pub buses: Vec<AudioBusConfig>,
    #[serde(default)]
    pub inputs: Vec<AudioInputConfig>,
    #[serde(default)]
    pub strips: Vec<AudioStripConfig>,
    #[serde(default)]
    pub monitor: AudioMonitorConfig,
    /// How long a clip's or playlist's sound fades out when Stop is pressed
    /// on it — on its tile or in the Audio Mixer — before it pauses; 0 cuts.
    /// Left out, [`DEFAULT_STOP_FADE_SECS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_fade_secs: Option<f32>,
    /// Sound that comes with a live input — an NDI source's, a stream's, a
    /// camera's own — starts off and without Audio Auto, the operator's to
    /// switch on: for a show that has that sound another way already (a
    /// call's, taken from its app), where each one's sound over NDI beside
    /// it is an echo. Left out, it starts with Audio Auto, as a clip's does.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub live_starts_off: bool,
    /// The show's live sources have been given their strips (see
    /// [`AudioEngine::adopt_layer_strips`]): the strips its layers had
    /// under an older Nida are looked at once, and never after this is
    /// saved.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub live_by_source: bool,
}

/// A Stop's fade, unless another is chosen.
pub const DEFAULT_STOP_FADE_SECS: f32 = 2.0;
/// The longest a Stop's fade can be.
pub const MAX_STOP_FADE_SECS: f32 = 10.0;

/// The operator's headphones.
#[derive(
    Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
pub struct AudioMonitorConfig {
    /// Sound device the monitor plays on, by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// First output channel of the pair it plays on (0 = outputs 1-2).
    #[serde(default)]
    pub first_channel: u16,
    /// Monitor level, in dB.
    #[serde(default)]
    pub gain_db: f32,
    /// Bus heard when nothing is soloed; `None` is the first bus.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen: Option<String>,
}

impl AudioMixConfig {
    /// A fresh mixer: one bus called Master, which recordings and streams take
    /// by default.
    pub fn with_master() -> Self {
        Self {
            buses: vec![AudioBusConfig::new("Master")],
            // Made here, not read from an older Nida's file: its live
            // sources' strips are the sources' own from the start.
            live_by_source: true,
            ..Self::default()
        }
    }

    /// The room whose echo `bus` removes, as it plays: another bus there is,
    /// and `bus` not live (its callback mixes its own mics).
    pub fn echo_room_of<'a>(&self, bus: &'a AudioBusConfig) -> Option<&'a str> {
        bus.echo_room
            .as_deref()
            .filter(|room| *room != bus.uuid && !bus.live)
            .filter(|room| self.buses.iter().any(|b| b.uuid == *room))
    }

    /// The inputs that are microphones, by UUID: a sound device's input, not
    /// an app's sound and not the sound of a camera or capture card (often a
    /// laptop's, played in the room too).
    fn mics(&self) -> impl Iterator<Item = &AudioInputConfig> {
        self.inputs
            .iter()
            .filter(|i| i.app.is_none() && i.deck.is_none())
    }

    /// Each microphone and room it is to be cleaned of: every microphone,
    /// for each room a bus removes the echo of, sent there or not. A send
    /// turned on then has its canceller already knowing the room: made
    /// afresh it let 40 ms of the echo through (Max5). About 46 µs a block
    /// each.
    fn echo_wanted(&self) -> Vec<(String, String)> {
        let mut rooms: Vec<&str> = Vec::new();
        for bus in &self.buses {
            if let Some(room) = self.echo_room_of(bus) {
                if !rooms.contains(&room) {
                    rooms.push(room);
                }
            }
        }
        self.mics()
            .filter(|mic| self.strips.iter().any(|s| s.uuid == mic.uuid))
            .flat_map(|mic| rooms.iter().map(|room| (mic.uuid.clone(), (*room).to_string())))
            .collect()
    }
}

// ── What the UI and API see ─────────────────────────────────────────

/// One bus, as shown.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct AudioBusSnapshot {
    pub peak_db: [f32; 2],
    pub dynamics: DynamicsSnapshot,
    #[serde(flatten)]
    pub config: AudioBusConfig,
    /// Whether the chosen device is playing. `None` with no device chosen.
    pub device_ok: Option<bool>,
    /// Why it does not play as set: on another pair of outputs (the device
    /// has fewer), its live mixing refused, or why its device would not
    /// open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_note: Option<String>,
    /// Asked to play live (its mics mixed in its device's own callback):
    /// whether it does. `None` when not asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live: Option<bool>,
    /// Its insert as it runs; `None` without one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub insert_status: Option<AudioInsertStatus>,
    /// Post-fader peak per side, in dB.
    pub meter_db: [f32; 2],
}

/// Where a source's sound comes from.
#[derive(Debug, Clone, PartialEq, serde::Serialize, utoipa::ToSchema)]
pub enum AudioSourceKind {
    /// A video deck's soundtrack.
    Clip { deck_uuid: String },
    /// A live source's sound — an NDI source's, a stream's, a camera's own.
    /// `deck_uuid` is the first layer showing the source, `also` the others:
    /// one strip for the source, however many show it.
    Live {
        deck_uuid: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        also: Vec<String>,
    },
    /// A capture device.
    Input {
        device: String,
        left: u16,
        right: u16,
        /// The input it is the sound of, by deck UUID.
        #[serde(skip_serializing_if = "Option::is_none")]
        deck: Option<String>,
        /// The app whose sound it is, by bundle ID.
        #[serde(skip_serializing_if = "Option::is_none")]
        app: Option<String>,
    },
}

/// One source strip, as shown.
// A strip's buttons, each shown as it is: not one state machine.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct AudioSourceSnapshot {
    pub peak_db: [f32; 2],
    pub dynamics: DynamicsSnapshot,
    pub uuid: String,
    pub name: String,
    pub kind: AudioSourceKind,
    pub gain_db: f32,
    pub muted: bool,
    pub sends: Vec<String>,
    /// Each send's level and point, by bus UUID (none: unity, as its bus).
    pub send_settings: BTreeMap<String, SendConfig>,
    /// Buses it has been sent to (see [`AudioStripConfig::sent_before`]).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sent_before: Vec<String>,
    /// Audio Auto.
    pub auto: bool,
    pub follow: Option<String>,
    pub balance: f32,
    /// How long its sound is held back, in milliseconds.
    pub delay_ms: f32,
    /// How far it is on air where Audio Auto looks, 0 to 1 (0 without
    /// Audio Auto).
    pub on_air: f32,
    /// What its level is multiplied by for a fade: the on-air level while it
    /// moves, else 1.
    pub gate: f32,
    /// Soloed: heard on the monitor before its fader (PFL).
    pub solo: bool,
    /// Whether the source is there: the deck exists, the device is connected.
    pub live: bool,
    /// Post-fader peak per side, in dB.
    pub meter_db: [f32; 2],
    /// Its level before its fader, mute and Audio Auto, per side, in dB:
    /// what it plays, whether or not anyone hears it.
    pub signal_db: [f32; 2],
    /// Why an app's sound, its app running, could not be taken.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
    /// Its echo removal: one for each room a bus it is sent to removes the
    /// echo of (see [`AudioBusConfig::echo_room`]).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub echo: Vec<AudioEchoSnapshot>,
}

/// A microphone's echo removal, as its canceller has it.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct AudioEchoSnapshot {
    /// The bus the room's speakers play, by UUID.
    pub room: String,
    /// How far behind its sound the room's echo reaches the microphone, in
    /// milliseconds, once found.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<i32>,
    /// How much of the echo its filter takes out, in dB, once found.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removed_db: Option<f32>,
}

/// The monitor, as shown.
#[derive(Debug, Clone, Default, serde::Serialize, utoipa::ToSchema)]
pub struct AudioMonitorSnapshot {
    #[serde(flatten)]
    pub config: AudioMonitorConfig,
    /// Whether the chosen device is playing. `None` with no device chosen.
    pub device_ok: Option<bool>,
    /// Why it does not play as set (see [`AudioBusSnapshot::device_note`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_note: Option<String>,
    /// Whether something is soloed, so the monitor hears only that.
    pub soloing: bool,
    /// Monitor level per side, in dB.
    pub meter_db: [f32; 2],
}

/// An input device, as offered for a new source.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct AudioInputDevice {
    pub name: String,
    pub channels: u16,
}

/// Nida Audio — Nida's own loopback sound device, which other apps take as a
/// microphone (see [`crate::nida_audio`]): whether it is on this Mac.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
pub struct NidaAudioSnapshot {
    pub state: crate::nida_audio::State,
    /// It is being installed now: macOS is asking for the Mac's password.
    pub installing: bool,
}

/// The whole mixer, as shown.
#[derive(Debug, Clone, Default, serde::Serialize, utoipa::ToSchema)]
pub struct AudioMixSnapshot {
    pub buses: Vec<AudioBusSnapshot>,
    pub sources: Vec<AudioSourceSnapshot>,
    pub monitor: AudioMonitorSnapshot,
    pub output_devices: Vec<String>,
    /// Each listed output device's outputs, by name (0 when it would not
    /// say): the pairs a bus can be set to.
    pub output_channels: std::collections::BTreeMap<String, u16>,
    pub input_devices: Vec<AudioInputDevice>,
    /// Nida's own loopback device: a bus that plays on it is a microphone
    /// for other apps. Read when the devices are listed.
    pub nida_audio: NidaAudioSnapshot,
    /// Apps whose sound can be taken as an input, making sound first.
    pub apps: Vec<crate::audio::app_sound::RunningApp>,
    /// The Audio Unit effects installed on this Mac, by maker then name —
    /// shared, not copied each frame.
    #[serde(serialize_with = "shared_list")]
    #[schema(value_type = Vec<AudioEffect>)]
    pub effects: Arc<Vec<AudioEffect>>,
    /// How long Stop fades a clip's or playlist's sound before it pauses;
    /// 0 cuts.
    pub stop_fade_secs: f32,
    /// New live sound starts off, without Audio Auto (see
    /// [`AudioMixConfig::live_starts_off`]).
    pub live_starts_off: bool,
    /// The clips and playlists whose sound is fading out to a stop now, by
    /// deck UUID — a Stop pressed, or the rundown's fade.
    pub stopping: Vec<String>,
}

/// A shared list, written as the list.
fn shared_list<S: serde::Serializer, T: serde::Serialize>(
    list: &Arc<Vec<T>>,
    s: S,
) -> Result<S::Ok, S::Error> {
    serde::Serialize::serialize(list.as_slice(), s)
}

// ── Engine ──────────────────────────────────────────────────────────

/// What a save is told beside the scene's live sources and its capture
/// cards ([`AudioEngine::config_for_saving_with`]).
#[derive(Default)]
pub struct SaveView<'a> {
    /// Which of the live sources that have Audio Auto are on air at this
    /// moment: strip, where its strip looks ([`AudioEngine::auto_follows`]),
    /// on air there.
    pub on_air: &'a [(String, Option<String>, bool)],
    /// The capture cards' sounds the mixer's next look will hand from one
    /// input to another: the strip it is under, the layer it goes to.
    pub handed: &'a [(String, String)],
    /// The layer each sounding capture card's sound is under at the
    /// mixer's next look.
    pub holders: &'a [String],
    /// Each live source's strip and the inputs showing the source that
    /// are OPEN — the ones the mixer counts at its look; an input that
    /// could not be opened is in the scene and shows nothing. `None`:
    /// every input the scene has is taken for open.
    pub open: Option<&'a [(String, Vec<String>)]>,
}

/// A live source's sound — an NDI source's, a stream's, a camera's own —
/// for [`AudioEngine::sync_live`]: one for one source, however many layers
/// show it.
pub struct LiveSound {
    /// Its strip's UUID. An NDI source's or a stream's is the source's own
    /// ([`live_strip_uuid`]): its settings are the source's, whichever
    /// layers show it, come and go. A camera's is its layer's.
    pub uuid: String,
    /// The layers showing the source, in the scene's order, at least one:
    /// Audio Auto hears it while any of them is on air.
    pub decks: Vec<String>,
    pub name: String,
    /// Changes when the sound has to be picked up afresh: another receiver,
    /// or a new rate or channel count.
    pub key: u64,
    /// The sound, when the mixer does not have it under this key yet
    /// ([`AudioEngine::live_key`]).
    pub feed: Option<LiveFeed>,
    /// The strip this very sound was under till now — a capture card's,
    /// whose sound is one of its layers' and has been given to another:
    /// the same sound, its feed and all that is buffered of it, goes on
    /// under this strip. Not a sound that stops and another that starts.
    pub was: Option<String>,
}

/// A live source's sound as the mixer has it.
struct Live {
    name: String,
    /// See [`LiveSound::key`].
    key: u64,
    /// See [`LiveSound::decks`].
    decks: Vec<String>,
}

/// The [`LiveSound::key`] of a live source none of whose receivers has sound
/// (yet, or any more): it is listed, its strip shown, and nothing is fed.
/// No receiver's key is this one.
pub const NO_FEED: u64 = 0;

/// What a strip is for layers the mixer has not seen showing its source
/// (`AudioEngine::as_found_by`): Off (`muted`), soloed.
struct Found {
    muted: bool,
    solo: bool,
}

/// How many sets of layers a source's On is remembered for
/// (`AudioEngine::shown_by`).
const SHOWN_BY_KEPT: usize = 64;

/// The strip of a live source (`uuid`) from the strips an older Nida kept
/// for its layers (`decks`, in the scene's order), and whether those
/// differed in what they do: the first layer's that has one — where the
/// layers shared a receiver (a stream's, `last_fed`), the last's. `None`
/// if no layer of it has a strip.
///
/// A stream's layers shared one receiver and one sink there, held by one of
/// them the file does not name: its strip is theirs only if they all have
/// one and all say the same — On too, where it is by hand; else it is Off,
/// without Audio Auto, and told. An NDI source's each
/// had a receiver of its own. Differing in ANYTHING a strip does — Audio
/// Auto, what it follows with it, its fader, balance, delay, its processing
/// where it is switched in, the buses it is sent to and each send's level
/// and point as they take effect — the one strip is Off and without Audio
/// Auto: one input's setting must not bring up, or anywhere, or any louder,
/// a source another input of it had otherwise. (The same effect set two
/// ways — a send "as its bus" and at that point by hand, a follow without
/// Audio Auto — is no difference.) Alike in all that, the source is On if
/// any of them was: it was heard then, through that layer.
fn strip_of_layers(
    config: &AudioMixConfig,
    uuid: &str,
    decks: &[String],
    last_fed: bool,
) -> Option<(AudioStripConfig, bool)> {
    let rows: Vec<Option<&AudioStripConfig>> = decks
        .iter()
        .map(|deck| config.strips.iter().find(|s| &s.uuid == deck))
        .collect();
    let theirs: Vec<&AudioStripConfig> = rows.iter().flatten().copied().collect();
    // (Of a stream the last's is shown — the one that Nida fed after a
    // start — for the operator to look at where they differ.)
    let taken = *if last_fed { theirs.last()? } else { theirs.first()? };
    let does = |s: &AudioStripConfig| {
        let mut sent: Vec<(String, u32, bool)> = s
            .sends
            .iter()
            .filter_map(|bus| config.buses.iter().find(|b| b.uuid == *bus))
            .map(|bus| {
                let send = s.send_to(bus);
                (send.bus, send.gain.to_bits(), send.pre)
            })
            .collect();
        sent.sort();
        (
            // (What it follows counts with Audio Auto only.)
            (s.auto, s.auto.then(|| s.follow.clone())),
            (s.gain_db.to_bits(), s.balance.to_bits(), s.delay_ms.to_bits()),
            (
                s.low_cut.enabled.then_some(s.low_cut),
                s.gate.enabled.then_some(s.gate),
                s.eq.enabled.then_some(s.eq),
                s.de_esser.enabled.then_some(s.de_esser),
                s.leveler.enabled.then_some(s.leveler),
                s.compressor.enabled.then_some(s.compressor),
            ),
            sent,
        )
    };
    let mut differing = theirs.iter().any(|s| does(s) != does(taken));
    if last_fed {
        // A stream had ONE sink there, held by one of its layers — the
        // last to have taken it, which the file does not say: the last in
        // the scene after a start, any of them in a show that ran on. So
        // which strip was heard is known only if they all say the same: a
        // layer without one (it would have been given a new one), or one
        // On by hand and one Off, is a difference too.
        differing |= rows.iter().any(Option::is_none)
            || (!taken.auto && theirs.iter().any(|s| s.muted != taken.muted));
    }
    let mut strip = AudioStripConfig {
        uuid: uuid.to_string(),
        layers: decks.to_vec(),
        ..taken.clone()
    };
    if differing {
        strip.muted = true;
        strip.auto = false;
    } else {
        // Alike in what they do: every layer had its own receiver, and the
        // source was heard while any of their strips was On. (A stream's,
        // by hand, are all On or all Off here; with Audio Auto On was
        // where a picture was.)
        strip.muted = theirs.iter().all(|s| s.muted);
    }
    Some((strip, differing))
}

/// Whether the strip a running source had at a load (`its_own`, see
/// `AudioEngine::held`) is its strip still, the scene now showing the
/// source by `shown`: the strip the settings loaded have for it (in
/// `strips`) is for layers none of which shows it, and one of its own
/// still does.
fn held_stands(strips: &[AudioStripConfig], its_own: &AudioStripConfig, shown: &[String]) -> bool {
    let the_shows = strips
        .iter()
        .any(|s| s.uuid == its_own.uuid && s.layers.iter().any(|layer| shown.contains(layer)));
    !the_shows && its_own.layers.iter().any(|layer| shown.contains(layer))
}

/// What a copy of a LAYER's strip (a capture card's) names in its `layers`,
/// before that layer's UUID: it reads as a source's own strip's UUID, which
/// marks the strip as a copy ([`AudioStripConfig::is_a_copy`]).
const COPY_OF_A_LAYERS: &str = "live-of-";

/// Whether `uuid` is a strip that is a source's own ([`live_strip_uuid`]):
/// the same in every show, where a layer's strip — a clip's, a capture
/// card's — is its layer's, and another show's only if that show is a copy.
pub fn is_source_strip(uuid: &str) -> bool {
    uuid.starts_with("live-")
}

/// The UUID of the strip of the live source `source` (`ndi:<its name>`,
/// `stream:<its address>`): the same for the same source in every show and
/// every run, so the strip saved is found again — and nothing a path or a
/// URL would trip over, whatever the source is called.
pub fn live_strip_uuid(source: &str) -> String {
    // FNV-1a: the standard library's hasher may change between Rusts.
    let hash = source.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("live-{hash:016x}")
}

/// Where a live source's sound comes from: interleaved PCM at its own rate.
pub struct LiveFeed {
    pub rx: crossbeam_channel::Receiver<crate::audio::PcmChunk>,
    pub rate: u32,
    pub channels: u16,
}

/// A clip the scene has, for [`AudioEngine::sync_clips`].
pub struct ClipSource {
    pub deck_uuid: String,
    pub name: String,
    pub shared: Arc<ClipAudioShared>,
}

/// Why a mixer edit was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioMixError {
    NoSuchBus(String),
    NoSuchSource(String),
    NoSuchInput(String),
    /// The inputs showing a live source are not the ones the mixer last
    /// saw — one added, removed or brought back by a command just before
    /// this one, or a show just opened: its strip takes no command till
    /// the mixer has looked, a frame on.
    InputsChanged(String),
}

impl std::fmt::Display for AudioMixError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSuchBus(u) => write!(f, "no audio bus with uuid '{u}'"),
            Self::NoSuchSource(u) => write!(f, "no audio source with uuid '{u}'"),
            Self::NoSuchInput(u) => write!(f, "no audio input with uuid '{u}'"),
            Self::InputsChanged(u) => write!(
                f,
                "the inputs of audio source '{u}' have just changed — send the command again"
            ),
        }
    }
}

/// An input device's subscription with the capture manager.
/// A live bus wanted: its mics' capture, and each mic by input UUID with
/// its channels.
type LiveWanted = (crate::audio::AudioSourceId, Vec<(String, (u16, u16))>);

/// A live bus's feed (see [`AudioBusConfig::live`]): its mics, every one in each
/// frame, straight from their capture's callback, and each mic — by input
/// UUID, with its channels — with its gain as the bus's callback reads it.
struct LiveBusFeed {
    source_id: crate::audio::AudioSourceId,
    token: crate::audio::PcmToken,
    frames: crossbeam_channel::Receiver<crate::audio::LiveFrame>,
    counts: Arc<crate::audio::LiveCounts>,
    mics: Vec<(String, (u16, u16), Arc<std::sync::atomic::AtomicU32>)>,
    /// Its mics' and its own processing, as the callback reads them.
    control: Arc<live::LiveControl>,
    /// The rest of the bus, from the mix to the callback.
    rest: (
        crossbeam_channel::Sender<reader::Frame>,
        crossbeam_channel::Receiver<reader::Frame>,
    ),
}

/// Sound devices as listed: outputs with their channel counts, inputs; and
/// the Audio Unit effects installed.
type DeviceListing = (
    Vec<(String, u16)>,
    Vec<AudioInputDevice>,
    Vec<AudioEffect>,
    crate::nida_audio::State,
);

/// How an install of Nida Audio ended (see [`crate::nida_audio::install`]).
pub type NidaAudioInstalled = Result<crate::nida_audio::Outcome, String>;

struct LiveInput {
    source_id: crate::audio::AudioSourceId,
    token: crate::audio::PcmToken,
    /// Its capture's sample rate.
    rate: u32,
    /// What was subscribed: the device, by name, and its channels.
    device: String,
    left: u16,
    right: u16,
}

impl LiveInput {
    /// Whether `input` is still what this subscribed to.
    fn serves(&self, input: &AudioInputConfig) -> bool {
        input.app.is_none()
            && input.device == self.device
            && input.left == self.left
            && input.right == self.right
    }
}



/// A bus's insert running the Audio Unit `component`, loading on a thread
/// of its own. Out of Nida's process; Apple's own may run in it.
#[cfg(target_os = "macos")]
fn make_insert(bus: &str, component: &str, settings: Option<Vec<u8>>) -> insert::Insert {
    let component = component.to_string();
    insert::Insert::new(
        bus,
        Box::new(move || {
            let apple = component.ends_with(":appl");
            au_host::Hosted::open_as(&component, apple, settings.as_deref()).map(|hosted| {
                log::info!(
                    "Audio insert '{component}' loaded {}, {:.1} ms latency",
                    if hosted.in_process { "inside Nida (Apple's own)" } else { "out of process" },
                    hosted.latency_secs * 1000.0
                );
                Box::new(hosted) as Box<dyn insert::Effect>
            })
        }),
    )
}

#[cfg(not(target_os = "macos"))]
fn make_insert(bus: &str, _component: &str, _settings: Option<Vec<u8>>) -> insert::Insert {
    insert::Insert::new(bus, Box::new(|| Err("Audio Units are only on macOS".to_string())))
}

/// A live bus's processing as set: its own compressor, limiter and delay,
/// and each of `mics` (input UUIDs, in its feed's order) as its strip's low
/// cut, leveler, compressor and balance. A mic's own delay is left out: it
/// meets a late camera's picture, and the room's speakers want the voice as
/// the speaker talks.
fn live_settings<'a>(
    config: &AudioMixConfig,
    bus: &str,
    mics: impl Iterator<Item = &'a str>,
) -> Option<live::LiveSettings> {
    let cfg = config.buses.iter().find(|b| b.uuid == bus)?;
    let mut settings = live::LiveSettings {
        compressor: cfg.compressor,
        limiter: cfg.limiter,
        delay_ms: cfg.delay_ms,
        ..live::LiveSettings::default()
    };
    for (slot, uuid) in settings.mics.iter_mut().zip(mics) {
        if let Some(strip) = config.strips.iter().find(|s| s.uuid == uuid) {
            *slot = live::LiveMicSettings {
                low_cut: strip.low_cut,
                gate: strip.gate,
                eq: strip.eq,
                de_esser: strip.de_esser,
                leveler: strip.leveler,
                compressor: strip.compressor,
                balance: strip.balance,
            };
        }
    }
    Some(settings)
}

/// Key of the monitor's device among the bus devices. Bus UUIDs are hex, so
/// this cannot collide with one.
const MONITOR_KEY: &str = "monitor";

/// How often a missing device is looked for again.
const RETRY: Duration = Duration::from_secs(2);



/// The mixer: its settings, the thread that mixes, and the devices it plays.
pub struct AudioEngine {
    config: AudioMixConfig,
    core: Arc<Mutex<MixCore>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    rings: HashMap<String, Arc<OutputRing>>,
    /// The devices the buses play on, opened on a thread of their own.
    outputs: outputs::Outputs,
    clips: HashMap<String, (String, Arc<ClipAudioShared>)>,
    /// Live sources' sound, by its strip's UUID.
    lives: HashMap<String, Live>,
    inputs: HashMap<String, LiveInput>,
    inputs_tried: Option<Instant>,
    /// The capture manager's count of captures opened at the last try (see
    /// `AudioManager::landed`): one opened since, the inputs are looked
    /// for again at once.
    inputs_landed: u64,
    /// The thread taking apps' sound (see [`Self::keep_apps`]).
    apps: apps::Apps,
    /// Why each app input's sound, its app running, was not taken, by UUID.
    apps_refused: HashMap<String, String>,
    /// Each app input's generation (see [`apps`]): moved on when its sound is
    /// dropped here rather than by the app sound thread.
    apps_generation: HashMap<String, u64>,
    /// Apps whose sound can be taken, as last listed.
    running_apps: Vec<crate::audio::app_sound::RunningApp>,
    /// Last frame's on-air level of every Audio Auto source, 0 to 1.
    on_air: HashMap<String, f32>,
    /// Sources a rundown step is fading out, 0 to 1 — Audio Auto or not:
    /// what their sound is multiplied by.
    step_fades: HashMap<String, f32>,
    /// Sources soloed to the monitor. Live, never saved: a show should not
    /// reopen with the headphones stuck on one microphone.
    solos: std::collections::HashSet<String>,
    /// The buses the mixing thread has, as last applied: a new one is built
    /// before the mixer is held (see [`Self::apply`]).
    applied_buses: std::collections::HashSet<String>,
    output_devices: Vec<String>,
    output_channels: std::collections::BTreeMap<String, u16>,
    input_devices: Vec<AudioInputDevice>,
    effects: Arc<Vec<AudioEffect>>,
    /// Each bus's insert component as the mixing thread has it.
    applied_inserts: HashMap<String, String>,
    /// Every bus's insert made afresh on the next apply — or taken out —
    /// whatever was applied (a show loaded).
    remake_inserts: bool,
    /// What a source's strip was — Off (`muted`), soloed — when a layer
    /// last showed it: as the show's scene was loaded, and whenever a layer
    /// stopped showing the source (layer, muted, solo; the newest last).
    /// When the layers showing a source have all gone and one comes that
    /// showed it before — the show's own, a removal undone — the strip is
    /// as it was with that one; shown by layers that never showed it,
    /// added anew, it starts Off and not soloed ([`Self::sync_live`]).
    /// More layers kept for a source than undo has steps.
    shown_by: HashMap<String, Vec<(String, bool, bool)>>,
    /// The live sources whose strips a reload carried over from the running
    /// mixer, the settings loaded having none for them ([`Self::reload`]):
    /// let go again for those the scene loaded has not
    /// ([`Self::keep_carried_strips_of`]).
    carried: Vec<String>,
    /// The source strips whose inputs are not exactly the ones the mixer
    /// last saw, as the last command found the scene
    /// ([`Self::note_inputs_now`]): an input of the source added, removed,
    /// brought back or exchanged by a command before it, or a show opened
    /// that has the source on other inputs. `None` when no command has
    /// looked since the mixer did. Whose strip it is to be, and what it is
    /// for the inputs there then, the mixer says when it next looks
    /// ([`Self::sync_live`]) — a frame on. Till then a command for such a
    /// strip is REFUSED ([`AudioMixError::InputsChanged`]), as an older
    /// Nida refused one for a layer its mixer had not seen yet. So a strip
    /// is only ever set with exactly the inputs the mixer knows showing
    /// its source: what it is then is theirs, all of them — nothing is
    /// taken for an input that is gone or yet to come, to be undone by
    /// what is remembered for another, lost with a strip that goes, or
    /// saved for the wrong one.
    unsettled: Option<std::collections::HashSet<String>>,
    /// The source strips taken at a load from an older Nida's layer strips
    /// for the layers then running ([`Self::load`]): the show's own layers
    /// decide at the look-over, and if they have no strip, neither has the
    /// source ([`Self::adopt_layer_strips`]). With each, whether those
    /// strips — the same in everything — say Off: at the load the source
    /// is never On where it is Off now, since the show may have it on
    /// other layers that say Off; where no scene comes with the settings
    /// and nothing is looked over, the running layers ARE the show's, and
    /// the mixer's look makes it as they say.
    taken_at_load: Vec<(String, Option<bool>)>,
    /// Each layer showing a live source, with the source's strip, as the
    /// last command found the scene ([`Self::note_inputs_now`]): what a
    /// layer's UUID names to a command (`strip_named`).
    named_now: HashMap<String, String>,
    /// The sources running at a load ([`Self::load`]) of which the
    /// settings loaded do NOT have the strip of this very input — they
    /// have the source's strip for another input (`held`), or none (the
    /// one it has is carried), or an older Nida's for its layers, set
    /// differently. Each is left on the mixing thread EXACTLY as it is —
    /// On or Off, its level, its sends with their levels and points, its
    /// processing — till the mixer has looked at the scene
    /// ([`Self::sync_live`]): while the scene before still stands, nothing
    /// of the show loaded opens it, cuts it, sends it elsewhere or makes
    /// it louder. (The strip of the very input running is the show's word
    /// for it, and is so at once, with the buses round it.)
    frozen: std::collections::HashSet<String>,
    /// The strip each of those had before the first load since the mixer
    /// last looked — whole: a second load in the same batch carries or
    /// holds THAT, sent wherever its own show has a bus, not what the load
    /// between left of it. And whether it was another show's: a load of
    /// another show's settings, which say nothing of the source, came in
    /// between — the running show's own, loaded after it, do not carry it.
    as_they_were: HashMap<String, (AudioStripConfig, bool)>,
    /// How many times settings were loaded since the mixer last looked at
    /// the scene. After a load, the inputs that have gone by its next look
    /// were the show before's, and are not remembered by this one
    /// ([`Self::sync_live`]).
    loads_since_look: u32,
    /// How many times a scene was put in place of another since the mixer
    /// last looked — with settings loaded or, a backup from before the
    /// mixer was saved brought back, without. An input of the scene put
    /// in place is not the input before, removed: a card's strip does not
    /// go to it with the card's sound ([`Self::scene_replaced`]).
    scenes_since_look: u32,
    /// When the strip under each layer last had a capture card's sound: a
    /// count of the mixer's looks (`card_clock`), noted at every look for
    /// the layer the card's sound is under — and, at a load, for the
    /// strips the settings mark as having a card's sound, as the newest.
    /// Where a card's inputs have more than one strip, the card's sound
    /// is under the one that had it last ([`Self::card_strip_had`]). In a
    /// show's file that one names its own layer (`layers`), written by
    /// the save; this is the only record of it while the show runs.
    card_had: HashMap<String, u64>,
    card_clock: u64,
    /// Of those, the ones for which the settings loaded have a strip of
    /// the source's for OTHER inputs — each with the strip it had. The
    /// show's strip is its word for its own inputs and stays in the
    /// settings as its file has it. The look decides: the show's inputs
    /// came, or the scene stayed and the strip it had is its strip.
    held: HashMap<String, AudioStripConfig>,
    /// Each running insert's settings changes as last taken, by bus.
    insert_settings_seen: HashMap<String, u64>,
    /// Said once that there is no echo canceller here.
    echo_unavailable_logged: bool,
    /// A listing of the sound devices being made (see [`Self::rescan_devices`]).
    listing: Option<std::sync::mpsc::Receiver<DeviceListing>>,
    /// Asked to list the devices while a listing was being made: listed
    /// again once it is in — that one may have been made before a device
    /// came.
    list_again: bool,
    /// Whether Nida Audio is on this Mac, as the last listing found it.
    nida_audio: crate::nida_audio::State,
    /// Nida Audio being installed: macOS asks for the password on a thread
    /// of its own (see [`Self::install_nida_audio`]), which says how it
    /// ended and what is on the Mac since.
    nida_installing:
        Option<std::sync::mpsc::Receiver<(NidaAudioInstalled, crate::nida_audio::State)>>,
    /// How the last install ended, till the app has said so
    /// ([`Self::take_nida_audio_installed`]).
    nida_installed: Option<NidaAudioInstalled>,
    /// Each live bus's feed, by bus UUID (see [`AudioBusConfig::live`]).
    live_taps: HashMap<String, LiveBusFeed>,
    /// Why the live bus is played the usual way, as last said.
    live_refused: HashMap<String, String>,
    /// Each live bus's gain as its callback reads it, by bus UUID.
    live_bus_gains: HashMap<String, Arc<std::sync::atomic::AtomicU32>>,
    /// The buses asked to play live now (their devices fed by their
    /// callbacks, not their rings).
    live_posted: std::collections::HashSet<String>,
}

impl Default for AudioEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioEngine {
    /// A mixer with one Master bus, mixing from now on.
    ///
    /// # Panics
    ///
    /// Panics if the OS refuses to start the mixing thread.
    pub fn new() -> Self {
        Self::with_openers(outputs::Openers::system(), Box::new(apps::SystemTaps))
    }

    /// A mixer whose buses' devices are opened by `open` — none of them live
    /// (see `outputs::Openers::standing_in`) — taking apps' sound through
    /// the system.
    ///
    /// # Panics
    ///
    /// Panics if the OS refuses to start the mixing or device thread.
    #[cfg(test)]
    fn with_opener(open: outputs::Opener) -> Self {
        Self::with_parts(open, Box::new(apps::SystemTaps))
    }

    /// A mixer whose buses' devices are opened by `open` — none of them live
    /// — and whose apps' sound is taken through `taps`.
    ///
    /// # Panics
    ///
    /// Panics if the OS refuses to start the mixing, device or app sound
    /// thread.
    #[cfg(test)]
    fn with_parts(open: outputs::Opener, taps: Box<dyn apps::Taps>) -> Self {
        Self::with_openers(outputs::Openers::standing_in(open), taps)
    }

    /// A mixer whose buses' devices are opened by `open` and whose apps'
    /// sound is taken through `taps`.
    ///
    /// # Panics
    ///
    /// Panics if the OS refuses to start the mixing, device or app sound
    /// thread.
    fn with_openers(open: outputs::Openers, taps: Box<dyn apps::Taps>) -> Self {
        let core = Arc::new(Mutex::new(MixCore::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let core = core.clone();
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("audio-mix".into())
                .spawn(move || run_mixer(&core, &stop))
                .expect("failed to start the audio mixing thread")
        };
        let mut engine = Self {
            config: AudioMixConfig::default(),
            core,
            stop,
            thread: Some(thread),
            rings: HashMap::new(),
            outputs: outputs::Outputs::spawn(open),
            clips: HashMap::new(),
            lives: HashMap::new(),
            inputs: HashMap::new(),
            inputs_tried: None,
            inputs_landed: 0,
            apps: apps::Apps::spawn(taps),
            apps_refused: HashMap::new(),
            apps_generation: HashMap::new(),
            running_apps: Vec::new(),
            on_air: HashMap::new(),
            step_fades: HashMap::new(),
            solos: std::collections::HashSet::new(),
            applied_buses: std::collections::HashSet::new(),
            output_devices: Vec::new(),
            output_channels: std::collections::BTreeMap::new(),
            effects: Arc::default(),
            applied_inserts: HashMap::new(),
            remake_inserts: false,
            carried: Vec::new(),
            unsettled: None,
            taken_at_load: Vec::new(),
            named_now: HashMap::new(),
            frozen: std::collections::HashSet::new(),
            as_they_were: HashMap::new(),
            loads_since_look: 0,
            scenes_since_look: 0,
            card_had: HashMap::new(),
            card_clock: 0,
            held: HashMap::new(),
            shown_by: HashMap::new(),
            insert_settings_seen: HashMap::new(),
            echo_unavailable_logged: false,
            input_devices: Vec::new(),
            listing: None,
            list_again: false,
            nida_audio: crate::nida_audio::State::default(),
            nida_installing: None,
            nida_installed: None,
            live_taps: HashMap::new(),
            live_refused: HashMap::new(),
            live_bus_gains: HashMap::new(),
            live_posted: std::collections::HashSet::new(),
        };
        engine.load(AudioMixConfig::with_master());
        engine
    }

    /// The saved settings.
    pub fn config(&self) -> &AudioMixConfig {
        &self.config
    }

    /// Whether any meter moves: a bus heard above `floor_db` dBFS, or a
    /// source playing above it — heard or not, as its strip shows it.
    pub fn sounding(&self, floor_db: f32) -> bool {
        let floor = 10f32.powf(floor_db / 20.0);
        let Ok(core) = self.core.lock() else {
            return false;
        };
        let loud = |[l, r]: reader::Frame| l.max(r) > floor;
        core.buses.iter().any(|bus| loud(bus.meter()))
            || core.sources.iter().any(|source| loud(source.signal()))
    }

    /// How long Stop fades a sound out before it pauses; 0 cuts.
    pub fn stop_fade_secs(&self) -> f32 {
        self.config
            .stop_fade_secs
            .filter(|secs| secs.is_finite())
            .map_or(DEFAULT_STOP_FADE_SECS, |secs| secs.clamp(0.0, MAX_STOP_FADE_SECS))
    }

    /// Set how long Stop fades a sound out; 0 cuts. Refused unless finite
    /// and from 0 to [`MAX_STOP_FADE_SECS`].
    pub fn set_stop_fade_secs(&mut self, secs: f32) -> bool {
        if !secs.is_finite() || !(0.0..=MAX_STOP_FADE_SECS).contains(&secs) {
            return false;
        }
        self.config.stop_fade_secs = Some(secs);
        true
    }

    /// Whether new live sound starts off, without Audio Auto (see
    /// [`AudioMixConfig::live_starts_off`]).
    pub fn live_starts_off(&self) -> bool {
        self.config.live_starts_off
    }

    /// Set whether new live sound starts off. The strips there are keep
    /// their settings.
    pub fn set_live_starts_off(&mut self, off: bool) {
        self.config.live_starts_off = off;
    }

    /// The settings as a show saves them. Each live source's own strip says
    /// the layers the scene shows the source by NOW (`scene`: strip, layers,
    /// whether it is a stream, of whose layers an older Nida fed the last
    /// alone — none if the scene has no input of it: a strip claims no
    /// layer that does not show its source). `cards`: each capture card's
    /// layers, in the scene's order.
    ///
    /// What the strip IS belongs to the layers the mixer has seen showing
    /// the source ([`AudioStripConfig::layers`], as of its last look). The
    /// scene showing it by none of those — an input replaced since, or
    /// added again and silent so far — the strip is saved as those layers
    /// will find it when their sound comes: as remembered for one of them
    /// (a removal undone) or a command made it that came with one of them
    /// there, else Off ([`Self::as_found_by`]). The input before was On;
    /// this one has never been.
    ///
    /// And for a Nida from before strips were the sources' own, which looks
    /// a strip up by its layer and gives a layer without one a new strip
    /// with Audio Auto on — a source switched Off here would come on
    /// there: a layer that has no strip of its own gets a copy of its
    /// source's under its UUID ([`AudioStripConfig::is_a_copy`]), made anew
    /// at every save (this Nida keeps none it loads — [`Self::load`] — so
    /// none for a layer that is gone waits in the file for whatever takes
    /// that UUID next). That Nida plays every layer's strip, so of a
    /// source On by hand one copy is On, and none where it has a strip of
    /// its own for one of the layers. A source the scene has that has no
    /// strip yet, in a show where new live sound starts off, gets one that
    /// says so — a capture card's too. A strip that Nida itself kept
    /// for a layer is left as it had it: its show opens there unchanged.
    /// This Nida reads none of them.
    pub fn config_for_saving(
        &self,
        scene: &[(String, Vec<String>, bool)],
        cards: &[Vec<String>],
    ) -> AudioMixConfig {
        self.config_for_saving_with(scene, cards, &SaveView::default())
    }

    /// [`Self::config_for_saving`], with what else the save is told
    /// ([`SaveView`]): which of the live sources that have Audio Auto are on air at this
    /// moment — with Audio Auto a strip's On is what Audio Auto makes of
    /// the picture when it next looks, a take that came before the save in
    /// the same batch included: it is saved as it will be then, not as it
    /// was a moment before the take; and the cards' sounds the next look
    /// will hand to another input.
    pub fn config_for_saving_with(
        &self,
        scene: &[(String, Vec<String>, bool)],
        cards: &[Vec<String>],
        view: &SaveView<'_>,
    ) -> AudioMixConfig {
        let SaveView {
            on_air,
            handed,
            holders,
            open,
        } = *view;
        // An older Nida's settings loaded with no scene, the mixer yet to
        // look: the strip under the running layers' ids is as it says
        // ([`Self::sync_live`]).
        let as_the_file_says: Vec<(&String, bool)> = self
            .taken_at_load
            .iter()
            .filter_map(|(uuid, they_say)| Some((uuid, (*they_say)?)))
            .collect();
        let mut config = self.config.clone();
        config.live_by_source = true;
        for (uuid, muted) in as_the_file_says {
            if let Some(strip) = config.strips.iter_mut().find(|strip| strip.uuid == *uuid) {
                strip.muted = muted;
            }
        }
        // A card's sound that the look will hand to another of its inputs
        // takes its strip along where that input has none (and no settings
        // were loaded since the mixer looked — see [`Self::sync_live`]):
        // saved under the input it goes to.
        // (And what Audio Auto has seen of the card goes with the strip;
        // of a strip the sound is handed TO, it has seen nothing.)
        let mut seen_as: Vec<(&String, Option<&String>)> = Vec::new();
        for (from, to) in handed {
            let in_the_show = self.loads_since_look == 0 && self.scenes_since_look == 0;
            let goes_along = in_the_show && !config.strips.iter().any(|strip| strip.uuid == *to);
            seen_as.push((to, goes_along.then_some(from)));
            if !goes_along {
                continue;
            }
            if let Some(strip) = config.strips.iter_mut().find(|strip| strip.uuid == *from) {
                strip.uuid.clone_from(to);
                strip.layers = vec![to.clone()];
            }
        }
        // A card's strip with Audio Auto: as Audio Auto will have it at
        // its next look, like a source's below.
        for strip in config.strips.iter_mut().filter(|strip| strip.auto && !is_source_strip(&strip.uuid)) {
            let where_it_looks = on_air
                .iter()
                .find(|(uuid, follow, _)| *uuid == strip.uuid && *follow == strip.follow);
            let Some((_, _, now)) = where_it_looks else {
                continue;
            };
            let sight_of = match seen_as.iter().find(|(to, _)| **to == strip.uuid) {
                Some((_, from)) => *from,
                None => Some(&strip.uuid),
            };
            let seen = sight_of.and_then(|uuid| self.on_air.get(uuid)).map(|level| *level > 0.0);
            if seen != Some(*now) && strip.muted == *now {
                strip.muted = !*now;
            }
        }
        // A source heard by the strip it had (`held`), the scene showing it
        // by its own inputs still and by none of the show's: that strip is
        // its strip when the mixer looks, and is what is saved.
        for (uuid, its_own) in &self.held {
            let shown = scene
                .iter()
                .find(|(of, ..)| of == uuid)
                .map_or(&[][..], |(_, layers, _)| &layers[..]);
            if held_stands(&config.strips, its_own, shown) {
                config.strips.retain(|s| s.uuid != *uuid);
                config.strips.push(its_own.clone());
            }
        }
        // A strip carried over a load that none of its layers shows in the
        // scene: another show's input's, which goes when the mixer looks
        // ([`Self::sync_live`]) — not this show's to save. Its source,
        // on an input of this show, is saved as new live sound is.
        config.strips.retain(|strip| {
            if !self.carried.contains(&strip.uuid) {
                return true;
            }
            if !is_source_strip(&strip.uuid) {
                // (A capture card's strip is its layer's: carried, it
                // stays with the layer — while the scene has that layer,
                // and the card's sound stays under it: handed to the
                // input the show has its strip for, the carried one goes
                // at the look.)
                return cards.iter().any(|layers| layers.contains(&strip.uuid))
                    && !handed.iter().any(|(from, _)| *from == strip.uuid);
            }
            self.lives.get(&strip.uuid).is_some_and(|live| {
                scene
                    .iter()
                    .any(|(uuid, layers, _)| *uuid == strip.uuid && layers.iter().any(|l| live.decks.contains(l)))
            })
        });
        let sends: Vec<String> = self.default_bus().map(str::to_string).into_iter().collect();
        // A source the scene has that has no strip yet — no sound from it
        // so far — in a show where new live sound starts off: the strip it
        // will be given, written now. The show says of it what it says of
        // every such source, and a copy of the show opened over a running
        // one finds that said, not nothing.
        if config.live_starts_off {
            for (uuid, layers, _) in scene {
                if layers.is_empty() || config.strips.iter().any(|strip| strip.uuid == *uuid) {
                    continue;
                }
                let strip = AudioStripConfig::new_live(uuid.clone(), sends.clone(), false, layers.clone());
                config.strips.push(strip);
            }
        }
        // The strips an older Nida kept itself, by the layer each is of.
        let its_own: Vec<AudioStripConfig> = config
            .strips
            .iter()
            .filter(|strip| !is_source_strip(&strip.uuid))
            .cloned()
            .collect();
        let has_its_own = |layer: &String| its_own.iter().any(|strip| strip.uuid == *layer);
        let mut copies: Vec<AudioStripConfig> = Vec::new();
        // The layers whose strips of that Nida's own no longer stand.
        let mut replaced: Vec<String> = Vec::new();
        for strip in &mut config.strips {
            if !is_source_strip(&strip.uuid) {
                continue;
            }
            let (shown, last_fed) = scene
                .iter()
                .find(|(uuid, ..)| *uuid == strip.uuid)
                .map_or((&[][..], false), |(_, decks, last_fed)| (&decks[..], *last_fed));
            // (New to the strip, the inputs the scene shows the source by:
            // none of them among those the mixer last saw showing it — or,
            // of a source not running, among the strip's own. By the
            // inputs that are open, as the mixer's look goes: one that
            // could not be opened is not one it will see.)
            let counted = open.map_or(shown, |open| {
                open.iter()
                    .find(|(uuid, _)| *uuid == strip.uuid)
                    .map_or(&[][..], |(_, layers)| &layers[..])
            });
            let known = self.lives.get(&strip.uuid).map_or(&strip.layers, |live| &live.decks);
            let comes = !counted.is_empty() && !counted.iter().any(|layer| known.contains(layer));
            if comes {
                let found = self.as_found_by(&strip.uuid, counted);
                strip.muted = found.muted || strip.auto;
            }
            // With Audio Auto: as Audio Auto will have it at its next look
            // ([`Self::set_on_air`]) — its picture come on air or gone
            // since it last looked, or these inputs seen for the first
            // time, the strip is switched to where the picture is.
            let where_it_looks = on_air
                .iter()
                .find(|(uuid, follow, _)| strip.auto && *uuid == strip.uuid && *follow == strip.follow);
            if let Some((_, _, now)) = where_it_looks {
                let seen = self.on_air.get(&strip.uuid).filter(|_| !comes).map(|level| *level > 0.0);
                if seen != Some(*now) && strip.muted == *now {
                    strip.muted = !*now;
                }
            }
            strip.layers = shown.to_vec();
            // The strips that Nida kept itself for these layers are left as
            // it had them — its show opens there unchanged — as long as
            // they still say what the source's strip says: read as this
            // Nida reads an older show ([`strip_of_layers`]), they give
            // this very strip. Once the strip has been changed here, they
            // are what it WAS: all of the source's layers get copies of it
            // as it is, theirs replaced.
            let as_they_say = strip_of_layers(&self.config, &strip.uuid, shown, last_fed);
            let same = |a: &AudioStripConfig, b: &AudioStripConfig| {
                // (Its On too, with Audio Auto or without: switched Off by
                // hand here, it is Off for that Nida.)
                let set = |s: &AudioStripConfig| AudioStripConfig {
                    uuid: String::new(),
                    layers: Vec::new(),
                    ..s.clone()
                };
                set(a) == set(b)
            };
            // (And only where they all say the same. Set differently, the
            // source started Off here, and told — and that Nida, which
            // plays each layer by its own strip, or a stream by whichever
            // holds its sink, would have it On through one of them: a show
            // saved here plays there as it does here.)
            // (Nor where two of an NDI source's are On by hand: that Nida,
            // a receiver to each layer, plays the source twice; here it is
            // heard once.)
            let on_twice = !last_fed
                && shown
                    .iter()
                    .filter(|layer| its_own.iter().any(|own| own.uuid == **layer && !own.muted && !own.auto))
                    .count()
                    > 1;
            let theirs_stand = !on_twice
                && as_they_say
                    .as_ref()
                    .is_some_and(|(theirs, differing)| !*differing && same(theirs, strip));
            if !theirs_stand {
                replaced.extend(shown.iter().filter(|layer| has_its_own(layer)).cloned());
            }
            // On by hand, the source is to be heard ONCE in that Nida. A
            // stream has one sink there, which ONE of its layers holds —
            // the last to have taken it, not always the last in the scene:
            // every layer's copy is as the strip, and it is heard once
            // whichever holds it. An NDI source's every layer has a
            // receiver there: the first that has no strip of that Nida's
            // own gets the On — and none does if one of its own is On
            // already.
            let own = |layer: &String| theirs_stand && has_its_own(layer);
            let heard_through = if theirs_stand
                && shown.iter().any(|layer| {
                    its_own.iter().any(|own| own.uuid == *layer && !own.muted && !own.auto)
                })
            {
                None
            } else {
                shown.iter().position(|layer| !own(layer))
            };
            for (nth, layer) in shown.iter().enumerate() {
                let mut copy = AudioStripConfig {
                    uuid: layer.clone(),
                    layers: vec![strip.uuid.clone()],
                    ..strip.clone()
                };
                if !copy.auto && !last_fed && Some(nth) != heard_through {
                    copy.muted = true;
                }
                copies.push(copy);
            }
        }
        config.strips.retain(|strip| !replaced.contains(&strip.uuid));
        // A capture card's sound is its layer's, here and there — but this
        // Nida gives it to the layer that has its strip, that one to the
        // first. A card that has none yet, in a show where new live sound
        // starts off: its first layer's, written now. And every other layer
        // of a card a copy of the one that has it, for that Nida — in
        // place of any strip left there from when that layer had the
        // card's sound.
        for layers in cards {
            // The card's strip: its sound is ONE layer's — the layer that
            // has it now, where it sounds; else, of a card not sounding,
            // the first of its layers that has a strip.
            // (As the look will have it: a strip the show has comes before
            // one a running layer carried over the show's settings loaded
            // again — which goes, at the look, if the show has the card's
            // strip under another layer.)
            // (The layer its sound is under at the next look is told to
            // the save, `holders` — told nothing, it is the one the mixer
            // has it under. Of a card not sounding: the strip that had
            // its sound last, [`Self::card_strip_had`].)
            let has_a_strip = |layer: &&String| config.strips.iter().any(|strip| strip.uuid == **layer);
            let the_shows = |layer: &&String| has_a_strip(layer) && !self.carried.contains(*layer);
            let sounds = |layer: &&String| {
                if holders.is_empty() {
                    self.lives.contains_key(*layer)
                } else {
                    holders.contains(*layer)
                }
            };
            let newest = layers.iter().filter(the_shows).filter_map(|layer| self.card_had.get(layer)).max();
            let marked = |layer: &&String| newest.is_some() && self.card_had.get(*layer) == newest;
            let holder = layers
                .iter()
                .filter(has_a_strip)
                .find(sounds)
                .or_else(|| layers.iter().filter(the_shows).find(marked))
                .or_else(|| layers.iter().find(the_shows))
                .or_else(|| layers.iter().find(has_a_strip));
            let mut has_it = holder
                .and_then(|layer| config.strips.iter().find(|strip| strip.uuid == *layer))
                .cloned();
            if has_it.is_none() && config.live_starts_off {
                if let Some(first) = layers.first() {
                    let strip = AudioStripConfig::new_live(first.clone(), sends.clone(), false, Vec::new());
                    config.strips.push(strip.clone());
                    has_it = Some(strip);
                }
            }
            let Some(has_it) = has_it else {
                continue;
            };
            // A strip left under another of its layers — one that had the
            // card's sound once — is the card's no longer: it is not saved
            // as one (opened, the show would give the card's sound to the
            // first layer that has a strip; an older Nida, to its first
            // layer). That layer gets a copy of the one that is, like the
            // rest.
            // (Every strip the card's layers have stays as it is: inputs
            // that look like one card may be two — one of two cards of a
            // model unplugged, its input bound to the other by name — and
            // a strip must not be lost to that. Only a layer that has none
            // gets a copy. A strip left behind under another input does
            // not arise here: the card's strip goes with its sound.)
            // But the file SAYS which of them has the card's sound: that
            // strip names its own layer (`layers`), the others none —
            // opened, the show gives the card's sound to that one,
            // wherever it is in the scene's order.
            for strip in config.strips.iter_mut().filter(|strip| layers.contains(&strip.uuid)) {
                strip.layers = if strip.uuid == has_it.uuid {
                    vec![strip.uuid.clone()]
                } else {
                    Vec::new()
                };
            }
            copies.extend(layers.iter().filter(|layer| **layer != has_it.uuid).map(|layer| {
                AudioStripConfig {
                    uuid: layer.clone(),
                    layers: vec![format!("{COPY_OF_A_LAYERS}{}", has_it.uuid)],
                    ..has_it.clone()
                }
            }));
        }
        // (And a strip left under a layer the scene no longer has says
        // nothing of a card's sound in what is saved: brought back, that
        // input does not take it from the one that has had it since.)
        for strip in &mut config.strips {
            if !is_source_strip(&strip.uuid) && !cards.iter().flatten().any(|layer| *layer == strip.uuid) {
                strip.layers.clear();
            }
        }
        // (One that Nida kept itself for a layer stays.)
        copies.retain(|copy| !config.strips.iter().any(|strip| strip.uuid == copy.uuid));
        config.strips.extend(copies);
        config
    }

    /// The strip a capture card's sound is under now, by the key its sound
    /// is picked up under ([`LiveSound::key`]) — a layer's, in the scene
    /// still or just removed from it.
    pub fn card_strip_with(&self, key: u64) -> Option<String> {
        self.lives
            .iter()
            .find(|(uuid, live)| live.key == key && !is_source_strip(uuid))
            .map(|(uuid, _)| uuid.clone())
    }

    /// The show's scene was put in place of the one before — a show opened
    /// or loaded again, a backup brought back — with sound settings or
    /// without. At the mixer's next look a card's strip does not go with
    /// its sound to an input of the scene put in place: that input is
    /// not the one before, removed — it is new there, as after a load of
    /// settings ([`Self::sync_live`]).
    /// (Nothing else is as after a load: with no settings loaded the
    /// strips are the running show's still, and an input that goes is
    /// remembered as it was, as one removed is.)
    pub fn scene_replaced(&mut self) {
        self.scenes_since_look += 1;
    }

    /// When the show's strip under the layer `uuid` last had a capture
    /// card's sound — a count that only grows; `None`, never (or the
    /// strip is not the show's own: [`Self::has_the_shows_strip`]). Where
    /// a card's inputs have more than one strip, the card's sound is
    /// under the one that had it LAST — when the show is opened (the one
    /// its file marks), and whenever the card's sound comes, wherever the
    /// strip is in the scene's order.
    pub fn card_strip_had(&self, uuid: &str) -> Option<u64> {
        self.card_had.get(uuid).copied().filter(|_| self.has_the_shows_strip(uuid))
    }

    /// Whether a strip is saved for `uuid` — its source in the scene or not.
    pub fn has_strip(&self, uuid: &str) -> bool {
        self.config.strips.iter().any(|s| s.uuid == uuid)
    }

    /// Whether the show has a strip for `uuid`: one of its own settings —
    /// not one carried over a load of them because they said nothing of
    /// that layer ([`Self::reload`]), which waits for the mixer's look.
    pub fn has_the_shows_strip(&self, uuid: &str) -> bool {
        self.has_strip(uuid) && !self.carried.iter().any(|carried| carried == uuid)
    }

    /// Replace every setting, as a show opened or loaded again does.
    /// Nothing that runs is reset by it — what is on air, what is soloed,
    /// the live sources' sound — as nothing ever was.
    ///
    /// A live source's own strip says which layers it belongs to
    /// ([`AudioStripConfig::layers`]), as a strip did by its very UUID when
    /// every layer had one. So, for a source that is running:
    /// - the settings loaded have its strip for a layer now showing it —
    ///   the same input, in a copy of the show or the show itself: it
    ///   applies at once, with the buses round it, On or Off as saved and
    ///   with what Audio Auto knows of it (a strip switched Off by hand on
    ///   air stays Off);
    /// - they have a strip of its name for OTHER layers, or for none (an
    ///   input that show had once): not this input's, and left as the
    ///   file has it — the show's word for its own layers, should the
    ///   scene bring them. The running input goes on exactly as it is
    ///   heard, under the strip it has (`held`), till the mixer has
    ///   looked ([`Self::sync_live`]);
    /// - they say nothing of it: it goes on as it is heard till the scene
    ///   is looked at ([`Self::sync_live`]), and is new live sound to this
    ///   show then — unless these are the running show's own settings
    ///   loaded again ([`Self::reload`]): then under the strip it has
    ///   (`carried`), exactly as set and sent only where a bus still is —
    ///   shown at the look by a layer it has now, the strip is its own;
    ///   else it was another input's and goes. In an older Nida's file the
    ///   strip under a running layer's own UUID is that input's, and is
    ///   taken here.
    pub fn load(&mut self, config: AudioMixConfig) {
        self.load_as(config, false);
    }

    /// As [`Self::load`], the settings being the RUNNING SHOW'S OWN, loaded
    /// again. One thing differs — where they say nothing of a running
    /// source: it joined since the show was saved, and keeps the strip it
    /// has (carried). Another show has no word for such a source — a copy
    /// with the very same layers neither: there it is new live sound, as
    /// when that show is opened cold, and the strip it has was the show
    /// before's.
    pub fn reload(&mut self, config: AudioMixConfig) {
        self.load_as(config, true);
    }

    /// A command is about to be carried out: the layers showing each live
    /// source at this moment (`now`: each source's strip and its layers).
    /// Nothing of the scene is taken in here — a layer added and removed
    /// again within one batch of commands never was. But a strip whose
    /// inputs are not exactly the ones the mixer last saw is marked: it
    /// takes no command till the mixer has looked (`unsettled`). And a
    /// layer names the strip of the source it shows now (`named_now`).
    pub fn note_inputs_now(&mut self, now: &[(String, Vec<String>)]) {
        self.note_inputs(now, None);
    }

    /// [`Self::note_inputs_now`], with the capture cards' layers the scene
    /// has now (`card_layers`): a card's strip is its layer's, and one
    /// whose layer an earlier command of the batch removed takes no
    /// command either — its sound, if the card has another input, is
    /// handed on at the look.
    pub fn note_inputs(&mut self, now: &[(String, Vec<String>)], card_layers: Option<&[String]>) {
        let mut unsettled = std::collections::HashSet::new();
        for (uuid, live) in &self.lives {
            if !is_source_strip(uuid) {
                if card_layers.is_some_and(|layers| !layers.contains(uuid)) {
                    unsettled.insert(uuid.clone());
                }
                continue;
            }
            let still = now
                .iter()
                .find(|(strip, _)| strip == uuid)
                .map_or(&[][..], |(_, decks)| &decks[..]);
            let as_seen = still.len() == live.decks.len() && still.iter().all(|deck| live.decks.contains(deck));
            if !as_seen {
                unsettled.insert(uuid.clone());
            }
        }
        // (Nor a source left as it is heard since a load — a capture card
        // too: what its strip is, the look says. A command taken before
        // would be for a strip that may go, or be lost to the next load.)
        unsettled.extend(self.frozen.iter().cloned());
        // (Nor a strip that is to be as an older file says at the look,
        // no scene having come: a command taken before would be undone by
        // it.)
        unsettled.extend(
            self.taken_at_load
                .iter()
                .filter(|(_, they_say)| they_say.is_some())
                .map(|(uuid, _)| uuid.clone()),
        );
        // (And a source the scene shows that the mixer does not have —
        // just added, or its sound not come: its inputs are none the
        // mixer has seen.)
        for (uuid, layers) in now {
            if !layers.is_empty() && !self.lives.contains_key(uuid) {
                unsettled.insert(uuid.clone());
            }
        }
        self.unsettled = Some(unsettled);
        self.named_now = now
            .iter()
            .flat_map(|(strip, decks)| decks.iter().map(move |deck| (deck.clone(), strip.clone())))
            .collect();
    }

    /// Whether the inputs of the strip `uuid` are not exactly the ones the
    /// mixer last saw, as the last command found the scene (`unsettled`).
    fn is_unsettled(&self, uuid: &str) -> bool {
        self.unsettled.as_ref().is_some_and(|unsettled| unsettled.contains(uuid))
    }

    /// What the strip `uuid` will be — Off, soloed — when the layers `decks`,
    /// none of which the mixer has seen showing its source, are seen: as
    /// remembered for one of them, the newest (a removal undone, the show's
    /// own layers), else Off and not soloed.
    fn as_found_by(&self, uuid: &str, decks: &[String]) -> Found {
        let remembered = self.shown_by.get(uuid).and_then(|of_it| {
            let (_, muted, solo) = of_it.iter().rev().find(|(layer, ..)| decks.contains(layer))?;
            Some((*muted, *solo))
        });
        let (muted, solo) = remembered.unwrap_or((true, false));
        Found { muted, solo }
    }

    /// Note what `uuid`'s strip was when the layer `deck` last showed it.
    fn note_shown_by(&mut self, uuid: &str, deck: &str, muted: bool, solo: bool) {
        let of_it = self.shown_by.entry(uuid.to_string()).or_default();
        of_it.retain(|(before, ..)| before != deck);
        of_it.push((deck.to_string(), muted, solo));
        if of_it.len() > SHOWN_BY_KEPT {
            of_it.remove(0);
        }
    }

    fn load_as(&mut self, mut config: AudioMixConfig, same_show: bool) {
        // A file not marked as keeping strips by source, with such strips in
        // it all the same: saved again by a Nida from before them, which
        // carried them along unread. Its layers' strips are its word; these
        // are from before it, and go.
        if !config.live_by_source {
            config.strips.retain(|strip| !is_source_strip(&strip.uuid));
        }
        // The copies written for such a Nida are not this one's to read —
        // nor to keep, for whatever takes a layer's UUID next.
        config.strips.retain(|strip| !strip.is_a_copy());
        for bus in &mut config.buses {
            bus.compressor = bus.compressor.sanitized();
            bus.limiter = bus.limiter.sanitized();
        }
        for strip in &mut config.strips {
            strip.compressor = strip.compressor.sanitized();
            strip.low_cut = strip.low_cut.sanitized();
            strip.gate = strip.gate.sanitized();
            strip.eq = strip.eq.sanitized();
            strip.de_esser = strip.de_esser.sanitized();
            strip.leveler = strip.leveler.sanitized();
        }
        // An app's sound whose input the show no longer has, or has as
        // something else — another app, a microphone under the same UUID —
        // stops now, not when the app sound thread next looks.
        let stale: Vec<String> = self
            .config
            .inputs
            .iter()
            .filter(|old| {
                old.app.is_some()
                    && !config
                        .inputs
                        .iter()
                        .any(|new| new.uuid == old.uuid && new.app == old.app)
            })
            .map(|old| old.uuid.clone())
            .collect();
        // A live bus's callback too, on its next call.
        for feed in self.live_taps.values() {
            feed.control.start_afresh();
        }
        for uuid in &stale {
            // Its refusal was the old app's: another app under the UUID,
            // not running, would show it.
            self.apps_refused.remove(uuid);
            *self.apps_generation.entry(uuid.clone()).or_default() += 1;
        }
        // Each live source's own strip, by the layers it belongs to (see
        // [`Self::load`]). First what every strip loaded says, noted for its
        // own layers: shown by one of them when the scene is looked at, its
        // source is as saved.
        self.shown_by.clear();
        self.carried.clear();
        self.taken_at_load.clear();
        self.unsettled = None;
        self.named_now.clear();
        let saved: Vec<(String, Vec<String>, bool)> = config
            .strips
            .iter()
            .filter(|strip| is_source_strip(&strip.uuid))
            .map(|strip| (strip.uuid.clone(), strip.layers.clone(), strip.muted))
            .collect();
        for (uuid, layers, muted) in &saved {
            for layer in layers {
                self.note_shown_by(uuid, layer, *muted, false);
            }
        }
        // Then the sources that are running — a capture card's sound too,
        // whose strip is its layer's: found by its UUID or not at all.
        let running: Vec<(String, Vec<String>)> = self
            .lives
            .iter()
            .map(|(uuid, live)| (uuid.clone(), live.decks.clone()))
            .collect();
        // (The strip each is heard by now: the one it had before the
        // first of the loads since the mixer last looked — whole, not as
        // a load before this one in the same batch cut its sends to that
        // show's buses — else its own.)
        let were = std::mem::take(&mut self.as_they_were);
        let before = &self.config;
        // (And whether that strip was another show's: a load before this
        // one, of another show, left the source without a strip.)
        let heard = |uuid: &str| {
            were.get(uuid)
                .map(|(strip, anothers)| (strip, *anothers))
                .or_else(|| before.strips.iter().find(|s| s.uuid == uuid).map(|strip| (strip, false)))
        };
        let mut as_they_were: HashMap<String, (AudioStripConfig, bool)> = HashMap::new();
        // (Those left without a strip by this load: new live sound to the
        // show when the mixer looks.)
        let mut strangers: Vec<String> = Vec::new();
        let mut held: HashMap<String, AudioStripConfig> = HashMap::new();
        let mut carried: Vec<String> = Vec::new();
        let mut taken_at_load: Vec<(String, Option<bool>)> = Vec::new();
        // Those of which the settings loaded do NOT have the strip of this
        // very input: left on the mixing thread exactly as they are till
        // the mixer has looked (`frozen`). (The strip of the very input,
        // with the buses round it, is so at once.)
        let mut as_heard: Vec<String> = Vec::new();
        for (uuid, decks) in &running {
            if let Some(strip) = config.strips.iter().find(|s| s.uuid == *uuid) {
                if is_source_strip(uuid) && !strip.layers.iter().any(|layer| decks.contains(layer)) {
                    // Another input's strip, or one of an input removed:
                    // the show's word for its own layers, when the scene
                    // brings them, and left as its file has it. The
                    // running input goes on exactly as it is heard, under
                    // the strip it has (sent only where a bus still is),
                    // till the mixer has looked: while the scene before
                    // still stands it is not opened, cut, sent elsewhere
                    // or made louder by a strip that is not its own.
                    if let Some((its_own, _)) = heard(uuid) {
                        let mut its_own = its_own.clone();
                        its_own.sends.retain(|bus| config.buses.iter().any(|b| &b.uuid == bus));
                        held.insert(uuid.clone(), its_own);
                        as_heard.push(uuid.clone());
                    }
                }
                continue;
            }
            // An older Nida's file: the strip under a running layer's UUID
            // is this input's. Asked of the running layers the file HAS a
            // strip for — one it has none for may not be the show's at
            // all, and says nothing against the others'. And they are
            // this input's word at once only if they are the SAME, in
            // everything they hold — On too, with Audio Auto or without:
            // the least difference, and which of them the show means is
            // for its own layers to say, at the look-over.
            if is_source_strip(uuid) && !config.live_by_source {
                let with_strips: Vec<String> = decks
                    .iter()
                    .filter(|deck| config.strips.iter().any(|s| s.uuid == **deck))
                    .cloned()
                    .collect();
                let whole = |deck: &String| {
                    config.strips.iter().find(|s| s.uuid == *deck).map(|s| AudioStripConfig {
                        uuid: String::new(),
                        layers: Vec::new(),
                        ..s.clone()
                    })
                };
                let the_same = with_strips.windows(2).all(|two| whole(&two[0]) == whole(&two[1]));
                if let Some((mut strip, differing)) = strip_of_layers(&config, uuid, &with_strips, true) {
                    let differing = differing || !the_same;
                    // Which of its layers the show has the source on is not
                    // known till its scene is there — these are the running
                    // ones, and the strip of one of them may say On where
                    // the show's own says Off. So: never On here where the
                    // source is Off now.
                    let running = heard(uuid).map(|(strip, _)| strip);
                    if let (true, Some(running)) = (differing, running) {
                        // Set differently — and one of them may be a strip
                        // left in the file of an input the show no longer
                        // has: which the show means is not known yet, and
                        // none of them is this input's word for certain.
                        // The source goes on exactly as it is heard, under
                        // the strip it has.
                        strip = running.clone();
                        strip.sends.retain(|bus| config.buses.iter().any(|b| &b.uuid == bus));
                        as_heard.push(uuid.clone());
                    } else {
                        strip.muted |= running.is_some_and(|running| running.muted);
                    }
                    let they_say = (!differing).then(|| {
                        let of = |deck: &String| config.strips.iter().find(|s| s.uuid == *deck);
                        with_strips.iter().filter_map(of).all(|s| s.muted)
                    });
                    // Till the scene is looked over, that is: the show may
                    // have the source on other layers, whose strips are
                    // its word then ([`Self::adopt_layer_strips`]) — this
                    // one is of the running layers, as a carried one is.
                    config.strips.push(strip);
                    carried.push(uuid.clone());
                    taken_at_load.push((uuid.clone(), they_say));
                    continue;
                }
            }
            // Nothing said of it. It goes on as it is heard (a capture
            // card too, whose strip is its layer's). The running show's
            // own settings loaded again: under the strip it has, exactly
            // as it is set; sent only where the settings loaded have a
            // bus, and nowhere else instead. Another show's — a copy with
            // the very same layers too — have no word for it: it is new
            // live sound there, given its strip as such when the mixer
            // looks; the one it has was the show before's.
            let Some((strip, anothers)) = heard(uuid) else {
                continue;
            };
            as_heard.push(uuid.clone());
            if !same_show || anothers {
                strangers.push(uuid.clone());
                continue;
            }
            let mut strip = strip.clone();
            strip.sends.retain(|bus| config.buses.iter().any(|b| &b.uuid == bus));
            config.strips.push(strip);
            carried.push(uuid.clone());
        }
        for uuid in &as_heard {
            if let Some((strip, anothers)) = heard(uuid) {
                as_they_were.insert(uuid.clone(), (strip.clone(), anothers || strangers.contains(uuid)));
            }
        }
        self.as_they_were = as_they_were;
        self.held = held;
        self.carried = carried;
        self.taken_at_load = taken_at_load;
        // (Anew at each load: a source left as heard since a load before
        // this one, in the same batch, whose very input's strip THIS one
        // has, is as this one says — at once.)
        self.frozen = as_heard.into_iter().collect();
        self.loads_since_look += 1;
        // What is heard is made anew from the settings loaded — but for
        // the running sources left as they are (`frozen`).
        if let Ok(mut core) = self.core.lock() {
            core.sources.retain(|s| !stale.contains(&s.uuid));
            for source in &mut core.sources {
                if self.frozen.contains(&source.uuid) {
                    continue;
                }
                source.dynamics = dynamics::SourceChain::default();
                source.held_peak = [0.0; 2];
                // Its cleanings' processing with it; what their cancellers
                // learnt of the room stays.
                for path in &mut source.echo {
                    path.chain = dynamics::SourceChain::default();
                }
            }
            for bus in &mut core.buses {
                // In place: no allocation with the mixer held.
                bus.dynamics.reset();
                bus.held_peak = [0.0; 2];
            }
        }
        self.config = config;
        // Which strip has each card's sound is the settings' word from
        // here: the ones they mark, and nothing noted before.
        self.card_had.clear();
        let now = self.card_clock;
        let marked = |strip: &&AudioStripConfig| !is_source_strip(&strip.uuid) && strip.layers.contains(&strip.uuid);
        self.card_had
            .extend(self.config.strips.iter().filter(marked).map(|strip| (strip.uuid.clone(), now)));
        // Its inserts made afresh, as its other processing is — and a bus
        // without one in the new show loses the old show's.
        self.remake_inserts = true;
        // Inputs are re-subscribed on the next `connect_inputs`.
        self.inputs_tried = None;
        self.apply();
    }

    /// Set bus `uuid`'s Audio Unit insert (`component` codes) or take it
    /// out. Named as this Mac lists it, else by its codes. The effect the
    /// bus has already, asked for again, is kept as it is — its settings
    /// and bypass with it.
    ///
    /// # Errors
    ///
    /// No such bus.
    pub fn set_insert(&mut self, uuid: &str, component: Option<String>) -> Result<(), AudioMixError> {
        let has = self
            .config
            .buses
            .iter()
            .find(|b| b.uuid == uuid)
            .ok_or_else(|| AudioMixError::NoSuchBus(uuid.into()))?
            .insert
            .as_ref()
            .map(|i| i.component.as_str());
        if has == component.as_deref() {
            return Ok(());
        }
        let insert = component.map(|component| AudioInsertConfig {
            name: self.effect_name(&component).unwrap_or_else(|| component.clone()),
            component,
            bypass: false,
            settings: None,
        });
        self.edit_bus(uuid, |b| b.insert = insert)
    }

    /// Open the window of bus `uuid`'s insert on this Mac's screen: the
    /// plug-in's own, or a generic list of its controls.
    ///
    /// # Errors
    ///
    /// No such bus, no effect on it, or the effect not loaded (yet).
    pub fn open_insert_window(&self, uuid: &str) -> Result<(), String> {
        let bus = self
            .config
            .buses
            .iter()
            .find(|b| b.uuid == uuid)
            .ok_or_else(|| format!("no audio bus with uuid '{uuid}'"))?;
        let insert = bus.insert.as_ref().ok_or_else(|| format!("'{}' has no effect", bus.name))?;
        let handle = self
            .core
            .lock()
            .ok()
            .and_then(|core| core.bus(uuid)?.insert.as_ref()?.status.handle())
            .ok_or_else(|| format!("'{}' is not loaded", insert.name))?;
        #[cfg(target_os = "macos")]
        {
            let unit = handle
                .downcast_ref::<au_host::SharedUnit>()
                .ok_or_else(|| format!("'{}' has no window", insert.name))?;
            au_editor::open(uuid.to_string(), format!("{} — {}", bus.name, insert.name), unit.clone());
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = handle;
            Err("Audio Units are only on macOS".into())
        }
    }

    /// Close the window of bus `uuid`'s insert, if open.
    pub fn close_insert_window(&self, uuid: &str) {
        #[cfg(target_os = "macos")]
        au_editor::close(uuid.to_string());
        #[cfg(not(target_os = "macos"))]
        let _ = uuid;
    }

    /// An installed effect's name, by its component codes.
    pub fn effect_name(&self, component: &str) -> Option<String> {
        self.effects.iter().find(|e| e.component == component).map(|e| e.name.clone())
    }

    /// The first bus, which new recordings and streams take.
    pub fn default_bus(&self) -> Option<&str> {
        self.config.buses.first().map(|b| b.uuid.as_str())
    }

    /// Clear a strip's held sample peaks without changing its audio settings.
    ///
    /// # Errors
    ///
    /// [`AudioMixError::InputsChanged`] for a source's strip whose inputs
    /// are not as the mixer saw them: to be asked again.
    pub fn reset_meter(&mut self, uuid: &str, bus: bool) -> Result<(), AudioMixError> {
        let named = if bus { uuid.to_string() } else { self.strip_named(uuid) };
        let uuid = named.as_str();
        if !bus && self.is_unsettled(uuid) {
            return Err(AudioMixError::InputsChanged(uuid.into()));
        }
        if let Ok(mut core) = self.core.lock() {
            if bus {
                if let Some(target) = core.buses.iter_mut().find(|target| target.uuid == uuid) {
                    target.held_peak = [0.0; 2];
                }
            } else if let Some(target) = core.sources.iter_mut().find(|target| target.uuid == uuid)
            {
                target.held_peak = [0.0; 2];
            }
        }
        Ok(())
    }

    /// Start a bus's loudness readings again — integrated, short-term and
    /// momentary — as a show starts. Its held peak stays.
    pub fn reset_loudness(&mut self, uuid: &str) {
        if let Ok(mut core) = self.core.lock() {
            if let Some(target) = core.buses.iter_mut().find(|target| target.uuid == uuid) {
                target.dynamics.reset_loudness();
            }
        }
    }

    /// Whether a bus with this UUID exists.
    pub fn has_bus(&self, uuid: &str) -> bool {
        self.config.buses.iter().any(|b| b.uuid == uuid)
    }

    /// A bus's name.
    pub fn bus_name(&self, uuid: &str) -> Option<&str> {
        self.config
            .buses
            .iter()
            .find(|b| b.uuid == uuid)
            .map(|b| b.name.as_str())
    }

    // ── Buses ───────────────────────────────────────────────────────

    /// Add a bus, returning its UUID.
    pub fn add_bus(&mut self, name: &str) -> String {
        let bus = AudioBusConfig::new(name);
        let uuid = bus.uuid.clone();
        self.config.buses.push(bus);
        self.apply();
        uuid
    }

    /// Remove a bus and every send to it.
    ///
    /// # Errors
    ///
    /// [`AudioMixError::NoSuchBus`] if there is no such bus.
    pub fn remove_bus(&mut self, uuid: &str) -> Result<(), AudioMixError> {
        let before = self.config.buses.len();
        self.config.buses.retain(|b| b.uuid != uuid);
        if self.config.buses.len() == before {
            return Err(AudioMixError::NoSuchBus(uuid.into()));
        }
        // (The strips sources had at a load, which the look may put back,
        // too: a bus that is gone is no strip's.)
        let kept = self.held.values_mut().chain(self.as_they_were.values_mut().map(|(strip, _)| strip));
        for strip in self.config.strips.iter_mut().chain(kept) {
            strip.sends.retain(|s| s != uuid);
            strip.send_settings.remove(uuid);
            strip.sent_before.retain(|s| s != uuid);
        }
        if self.config.monitor.listen.as_deref() == Some(uuid) {
            self.config.monitor.listen = None;
        }
        for bus in &mut self.config.buses {
            if bus.echo_room.as_deref() == Some(uuid) {
                bus.echo_room = None;
            }
        }
        // Its device is let go on the next frame, as it is no longer wanted.
        self.rings.remove(uuid);
        self.apply();
        Ok(())
    }

    /// Change one bus's settings with `edit`.
    ///
    /// # Errors
    ///
    /// [`AudioMixError::NoSuchBus`] if there is no such bus.
    pub fn edit_bus(
        &mut self,
        uuid: &str,
        edit: impl FnOnce(&mut AudioBusConfig),
    ) -> Result<(), AudioMixError> {
        let bus = self
            .config
            .buses
            .iter_mut()
            .find(|b| b.uuid == uuid)
            .ok_or_else(|| AudioMixError::NoSuchBus(uuid.into()))?;
        edit(bus);
        bus.gain_db = bus.gain_db.clamp(-96.0, 12.0);
        bus.delay_ms = bus.delay_ms.clamp(0.0, MAX_DELAY_MS);
        bus.compressor = bus.compressor.sanitized();
        bus.limiter = bus.limiter.sanitized();
        bus.live_frames = bus.live_frames.filter(|f| LIVE_FRAMES.contains(f));
        self.apply();
        Ok(())
    }

    // ── Sources ─────────────────────────────────────────────────────

    /// Add a capture device as a source, returning its UUID. Sent to the
    /// first bus, heard all the time.
    pub fn add_input(&mut self, name: &str, device: &str, left: u16, right: u16) -> String {
        self.add_device_input(name, device, left, right, None)
    }

    /// Add a capture device as the sound of an input's picture (a camera or
    /// capture card), returning its UUID. Like a clip's soundtrack it has
    /// Audio Auto on, so it is off until its picture goes on air.
    pub fn add_input_of_deck(
        &mut self,
        name: &str,
        device: &str,
        (left, right): (u16, u16),
        deck_uuid: &str,
    ) -> String {
        self.add_device_input(name, device, left, right, Some(deck_uuid))
    }

    fn add_device_input(
        &mut self,
        name: &str,
        device: &str,
        left: u16,
        right: u16,
        deck: Option<&str>,
    ) -> String {
        let uuid = crate::deck::generate_short_uuid();
        self.config.inputs.push(AudioInputConfig {
            uuid: uuid.clone(),
            name: name.to_string(),
            device: device.to_string(),
            left,
            right,
            deck: deck.map(str::to_string),
            app: None,
        });
        // Nida's own loopback as an input is sent NOWHERE to begin with: it
        // carries what a bus plays, and sent to that bus it would hear
        // itself. (As an input it is a meter of what the other app hears.)
        let sends = if crate::nida_audio::is_ours(device) {
            Vec::new()
        } else {
            self.default_bus().map(str::to_string).into_iter().collect()
        };
        self.config.strips.push(AudioStripConfig {
            compressor: CompressorConfig::default(),
            low_cut: LowCutConfig::default(),
            gate: GateConfig::default(),
            eq: EqConfig::default(),
            de_esser: DeEsserConfig::default(),
            leveler: LevelerConfig::default(),
            uuid: uuid.clone(),
            gain_db: 0.0,
            muted: deck.is_some(),
            sends,
            send_settings: BTreeMap::new(),
            sent_before: Vec::new(),
            auto: deck.is_some(),
            follow: None,
            balance: 0.0,
            delay_ms: 0.0,
            layers: Vec::new(),
        });
        self.inputs_tried = None;
        self.apply();
        uuid
    }

    /// Add an app's sound — a Zoom or Teams call's — as a source, returning
    /// its UUID: taken straight from the app while it runs (see
    /// [`Self::keep_apps`]), on like a microphone.
    pub fn add_app_input(&mut self, name: &str, app: &str) -> String {
        self.add_app_input_of(name, app, None)
    }

    /// As [`Self::add_app_input`], the sound of the input `deck` (by deck
    /// UUID) when one is given — PowerPoint's, of a PowerPoint input: Audio
    /// Auto switches it with that picture, and it goes when the input does.
    pub fn add_app_input_of(&mut self, name: &str, app: &str, deck: Option<&str>) -> String {
        let uuid =
            self.add_device_input(name, &crate::audio::app_sound::device_name(app), 0, 1, deck);
        if let Some(input) = self.config.inputs.iter_mut().find(|i| i.uuid == uuid) {
            input.app = Some(app.to_string());
        }
        uuid
    }

    /// The app whose sound the input `uuid` is, by bundle ID.
    #[must_use]
    pub fn app_of(&self, uuid: &str) -> Option<&str> {
        self.config
            .inputs
            .iter()
            .find(|i| i.uuid == uuid)?
            .app
            .as_deref()
    }

    /// The sound of app `app` tied to the deck `from` tied to `to` instead:
    /// one app's sound kept for the input of it still there.
    pub fn retie_app_inputs(&mut self, app: &str, from: &str, to: &str) {
        for input in &mut self.config.inputs {
            if input.app.as_deref() == Some(app) && input.deck.as_deref() == Some(from) {
                input.deck = Some(to.to_string());
            }
        }
    }

    /// Remove the inputs that are the sound of a deck that is going.
    pub fn remove_inputs_of_deck(&mut self, deck_uuid: &str) {
        let theirs: Vec<String> = self
            .config
            .inputs
            .iter()
            .filter(|i| i.deck.as_deref() == Some(deck_uuid))
            .map(|i| i.uuid.clone())
            .collect();
        for uuid in theirs {
            let _ = self.remove_input(&uuid);
        }
    }

    /// Open again the devices whose sound the inputs taken with deck
    /// `deck_uuid` take (a Reset input), in place: they keep listening. One
    /// not taken yet is looked for again at once.
    pub fn reopen_inputs_of_deck(
        &mut self,
        deck_uuid: &str,
        capture: &mut crate::audio::AudioManager,
    ) {
        for id in self.devices_of_deck(deck_uuid) {
            capture.reopen(id);
        }
        self.inputs_tried = None;
    }

    /// The capture devices the inputs taken with deck `deck_uuid` listen to.
    fn devices_of_deck(&self, deck_uuid: &str) -> Vec<crate::audio::AudioSourceId> {
        let mut ids: Vec<crate::audio::AudioSourceId> = self
            .config
            .inputs
            .iter()
            .filter(|i| i.app.is_none() && i.deck.as_deref() == Some(deck_uuid))
            .filter_map(|i| self.inputs.get(&i.uuid).map(|live| live.source_id))
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Whether a source is there to edit: a clip or live source in the
    /// scene now, or a configured input.
    fn has_source(&self, uuid: &str) -> bool {
        self.clips.contains_key(uuid)
            || self.lives.contains_key(uuid)
            || self.config.inputs.iter().any(|i| i.uuid == uuid)
    }

    /// Each live source's strip with Audio Auto — a sounding capture card's
    /// too — and where it looks for its picture (strip, follow) — the strip in the settings, and the one a
    /// running source had at a load, which may be its strip again when the
    /// mixer has looked (`held`): for the save, which is told where each
    /// is on air ([`Self::config_for_saving_with`]).
    pub fn auto_follows(&self) -> Vec<(String, Option<String>)> {
        let mut follows: Vec<(String, Option<String>)> = Vec::new();
        let strips = self.config.strips.iter().chain(self.held.values());
        // (A capture card's too, where the card sounds.)
        let live = |strip: &&AudioStripConfig| is_source_strip(&strip.uuid) || self.lives.contains_key(&strip.uuid);
        for strip in strips.filter(|strip| strip.auto).filter(live) {
            let looks = (strip.uuid.clone(), strip.follow.clone());
            if !follows.contains(&looks) {
                follows.push(looks);
            }
        }
        follows
    }

    /// Every source Audio Auto switches, with the deck whose picture it
    /// follows and where on air counts: (strip, deck, follow).
    pub fn auto_sources(&self) -> Vec<(String, String, Option<String>)> {
        self.config
            .strips
            .iter()
            .filter(|s| s.auto)
            .filter_map(|s| {
                let deck = if self.clips.contains_key(&s.uuid) {
                    s.uuid.clone()
                } else if let Some(live) = self.lives.get(&s.uuid) {
                    // The first of its layers; every one in `live_decks`.
                    live.decks.first()?.clone()
                } else {
                    self.config
                        .inputs
                        .iter()
                        .find(|i| i.uuid == s.uuid)?
                        .deck
                        .clone()?
                };
                Some((s.uuid.clone(), deck, s.follow.clone()))
            })
            .collect()
    }

    /// Remove a capture-device source. Its subscription is released on the
    /// next [`Self::connect_inputs`].
    ///
    /// # Errors
    ///
    /// [`AudioMixError::NoSuchInput`] if there is no such input.
    pub fn remove_input(&mut self, uuid: &str) -> Result<(), AudioMixError> {
        let before = self.config.inputs.len();
        self.config.inputs.retain(|i| i.uuid != uuid);
        if self.config.inputs.len() == before {
            return Err(AudioMixError::NoSuchInput(uuid.into()));
        }
        self.config.strips.retain(|s| s.uuid != uuid);
        self.solos.remove(uuid);
        self.apps_refused.remove(uuid);
        *self.apps_generation.entry(uuid.to_string()).or_default() += 1;
        if let Ok(mut core) = self.core.lock() {
            core.sources.retain(|s| s.uuid != uuid);
        }
        Ok(())
    }

    /// Change one source strip's settings with `edit`. The source must be in
    /// the scene now (a clip) or configured (an input).
    ///
    /// # Errors
    ///
    /// [`AudioMixError::NoSuchSource`] if there is no such source.
    pub fn edit_source(
        &mut self,
        uuid: &str,
        edit: impl FnOnce(&mut AudioStripConfig),
    ) -> Result<(), AudioMixError> {
        let uuid = &self.strip_named(uuid);
        let known = self.has_source(uuid);
        // (Its inputs not as the mixer saw them: not till it has looked.)
        if self.is_unsettled(uuid) {
            return Err(AudioMixError::InputsChanged(uuid.into()));
        }
        let Some(strip) = self.config.strips.iter_mut().find(|s| &s.uuid == uuid) else {
            return Err(AudioMixError::NoSuchSource(uuid.into()));
        };
        if !known {
            return Err(AudioMixError::NoSuchSource(uuid.into()));
        }
        edit(strip);
        strip.gain_db = strip.gain_db.clamp(-96.0, 12.0);
        strip.balance = if strip.balance.is_finite() {
            strip.balance.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        strip.delay_ms = if strip.delay_ms.is_finite() {
            strip.delay_ms.clamp(0.0, MAX_DELAY_MS)
        } else {
            0.0
        };
        strip.sends.dedup();
        strip.compressor = strip.compressor.sanitized();
        strip.low_cut = strip.low_cut.sanitized();
        strip.gate = strip.gate.sanitized();
        strip.eq = strip.eq.sanitized();
        strip.de_esser = strip.de_esser.sanitized();
        strip.leveler = strip.leveler.sanitized();
        self.apply();
        Ok(())
    }

    /// Solo a source to the monitor (pre-fader listen), or stop.
    ///
    /// # Errors
    ///
    /// [`AudioMixError::NoSuchSource`] if there is no such source.
    pub fn set_solo(&mut self, uuid: &str, solo: bool) -> Result<(), AudioMixError> {
        let uuid = &self.strip_named(uuid);
        if self.is_unsettled(uuid) {
            return Err(AudioMixError::InputsChanged(uuid.clone()));
        }
        if !self.has_source(uuid) {
            return Err(AudioMixError::NoSuchSource(uuid.clone()));
        }
        if solo {
            self.solos.insert(uuid.clone());
        } else {
            self.solos.remove(uuid);
        }
        self.apply();
        Ok(())
    }

    /// Change the monitor's settings with `edit`.
    ///
    /// # Errors
    ///
    /// [`AudioMixError::NoSuchBus`] if it is set to listen to a bus that does
    /// not exist.
    pub fn edit_monitor(
        &mut self,
        edit: impl FnOnce(&mut AudioMonitorConfig),
    ) -> Result<(), AudioMixError> {
        let mut monitor = self.config.monitor.clone();
        edit(&mut monitor);
        if let Some(bus) = &monitor.listen {
            if !self.has_bus(bus) {
                return Err(AudioMixError::NoSuchBus(bus.clone()));
            }
        }
        monitor.gain_db = monitor.gain_db.clamp(-96.0, 12.0);
        self.config.monitor = monitor;
        self.apply();
        Ok(())
    }

    /// Listen to what the monitor plays (diagnostics and tests).
    pub fn tap_monitor(&self) -> Option<BusTap> {
        Some(self.core.lock().ok()?.tap_monitor())
    }

    /// Bring the clip sources in line with the decks that have sound. A clip
    /// seen for the first time is sent to the first bus with Audio Auto on,
    /// so it is heard when it goes on air. Settings for a deck that goes away
    /// are kept, for an undo that brings it back.
    pub fn sync_clips(&mut self, clips: Vec<ClipSource>) {
        let same = clips.len() == self.clips.len()
            && clips.iter().all(|c| {
                self.clips
                    .get(&c.deck_uuid)
                    .is_some_and(|(name, shared)| name == &c.name && Arc::ptr_eq(shared, &c.shared))
            });
        if same {
            return;
        }
        let default_send: Vec<String> =
            self.default_bus().map(str::to_string).into_iter().collect();
        for clip in &clips {
            if !self.config.strips.iter().any(|s| s.uuid == clip.deck_uuid) {
                self.config.strips.push(AudioStripConfig {
                    compressor: CompressorConfig::default(),
                    low_cut: LowCutConfig::default(),
                    gate: GateConfig::default(),
                    eq: EqConfig::default(),
                    de_esser: DeEsserConfig::default(),
                    leveler: LevelerConfig::default(),
                    uuid: clip.deck_uuid.clone(),
                    gain_db: 0.0,
                    // Off air until it is taken there.
                    muted: true,
                    sends: default_send.clone(),
                    send_settings: BTreeMap::new(),
                    sent_before: Vec::new(),
                    auto: true,
                    follow: None,
                    balance: 0.0,
                    delay_ms: 0.0,
                    layers: Vec::new(),
                });
            }
        }
        self.clips = clips
            .into_iter()
            .map(|c| (c.deck_uuid, (c.name, c.shared)))
            .collect();
        if let Ok(mut core) = self.core.lock() {
            let inputs: Vec<&str> = self.config.inputs.iter().map(|i| i.uuid.as_str()).collect();
            core.sources.retain(|s| match &s.feed {
                Feed::Clip(shared) => self
                    .clips
                    .get(&s.uuid)
                    .is_some_and(|(_, live)| Arc::ptr_eq(live, shared)),
                Feed::Input(_) => inputs.contains(&s.uuid.as_str()),
                // Kept in step by `sync_live`.
                Feed::Live(_) => true,
                #[cfg(test)]
                Feed::Fifo(_) => true,
            });
            for (uuid, (_, shared)) in &self.clips {
                if core.source(uuid).is_none() {
                    core.sources
                        .push(Source::new(uuid.clone(), Feed::Clip(shared.clone())));
                }
            }
        }
        self.apply();
    }

    /// A show saved by a Nida in which every layer had a strip of its own,
    /// opened: each of its live sources (`sources`: its strip's UUID, the
    /// layers showing it in the scene's order, whether those shared one
    /// receiver) without a strip of its own is given one of its layers'
    /// ([`strip_of_layers`]). Copied: the layers' stay, for that Nida
    /// opening the show again.
    ///
    /// Once for a show: it is marked ([`AudioMixConfig::live_by_source`]),
    /// and a layer's strip is not looked at after — whatever the layer
    /// shows later is another source, with a strip of its own.
    ///
    /// Gives back the sources (by strip UUID) whose layers' strips did not
    /// all do the same: their strip starts Off and without Audio Auto, and
    /// the operator is to be told.
    pub fn adopt_layer_strips(&mut self, sources: &[(String, Vec<String>, bool)]) -> Vec<String> {
        if std::mem::replace(&mut self.config.live_by_source, true) {
            return Vec::new();
        }
        let mut differing = Vec::new();
        for (uuid, decks, last_fed) in sources {
            // What the show saved of a source — by its layer, here — comes
            // before the strip a running source carried over the load.
            let carried = self.carried.contains(uuid);
            if self.has_strip(uuid) && !carried {
                continue;
            }
            let Some((strip, differs)) = strip_of_layers(&self.config, uuid, decks, *last_fed) else {
                // The show's own layers have no strip for it — a stream's
                // last layer, saved before its sound ever came: then the
                // one taken at the load, from a layer that happened to be
                // running, is not the show's word either. It is a strip
                // carried, of layers none of which shows the source in
                // this scene: it goes at the mixer's look, which gives the
                // source a new one ([`Self::sync_live`]).
                continue;
            };
            if differs {
                differing.push(uuid.clone());
            }
            if carried {
                // The show's word now, no longer a strip carried.
                self.config.strips.retain(|s| &s.uuid != uuid);
                self.carried.retain(|c| c != uuid);
            }
            // Noted for its layers: shown by them when its sound comes, the
            // source is as the show has it.
            let muted = strip.muted;
            for deck in decks {
                self.note_shown_by(uuid, deck, muted, false);
            }
            self.config.strips.push(strip);
        }
        self.taken_at_load.clear();
        // Onto the mixing thread at once: a source running under a strip of
        // a show before is heard as the strip it was just given says, not
        // as it was till something else is changed.
        self.apply();
        differing
    }

    /// The strip `uuid` means: that one — or, given a layer of a live
    /// source, the source's. A live strip went by its layer's UUID before
    /// it was the source's own, and may still be asked for by it. As the
    /// last command found the scene, where one has looked: a layer names
    /// the strip of the source it shows now — one the mixer has yet to see
    /// too (its strip takes no command till the mixer has looked) — and a
    /// source's layer that an earlier command of the batch removed names
    /// none. Else by the layers as the mixer last had them.
    fn strip_named(&self, uuid: &str) -> String {
        if self.has_source(uuid) {
            return uuid.to_string();
        }
        let looked = self.unsettled.is_some();
        if let Some(strip) = self.named_now.get(uuid).filter(|_| looked) {
            return strip.clone();
        }
        match self.lives.iter().find(|(_, live)| live.decks.iter().any(|deck| deck == uuid)) {
            // (A command addressed to a layer that was removed is for no
            // strip — not for the source's, which another input may have.)
            Some((strip, _)) if looked && is_source_strip(strip) => uuid.to_string(),
            Some((strip, _)) => strip.clone(),
            None => uuid.to_string(),
        }
    }

    /// The key a live source's sound is picked up under, by its strip's
    /// UUID, if the mixer has it.
    pub fn live_key(&self, uuid: &str) -> Option<u64> {
        self.lives.get(uuid).map(|live| live.key)
    }

    /// Every live source the mixer has: (its strip, the layers showing it).
    /// Audio Auto hears a source while any of them is on air.
    pub fn live_decks(&self) -> Vec<(String, Vec<String>)> {
        self.lives
            .iter()
            .map(|(uuid, live)| (uuid.clone(), live.decks.clone()))
            .collect()
    }

    /// Bring the live sources' sound in line with the scene: a source seen
    /// for the first time gets a strip like a clip's — Audio Auto on, off
    /// until it goes on air, sent to the first bus; off and without Audio
    /// Auto in a show set so ([`AudioMixConfig::live_starts_off`]) — and
    /// one picked up under a new key gets its new feed; one whose receivers
    /// have no sound ([`NO_FEED`]) keeps its strip and is fed nothing.
    /// Settings for a source that goes are kept: for an undo that brings it
    /// back, and for the source, when it is shown again.
    pub fn sync_live(&mut self, sounds: Vec<LiveSound>) {
        // A sound handed from one strip to another (`was`): the mixing
        // thread's source, with its feed, what is buffered of it and its
        // processing as it runs, is the other strip's from here on — it
        // does not stop under the one to start anew under the other. All
        // of them taken up first and then put down (two cards may change
        // places); a sound that was under a strip one is put down on, and
        // was not itself handed on, is another's, and goes.
        let moves: Vec<(String, String, Vec<String>)> = sounds
            .iter()
            .filter_map(|sound| {
                let from = sound.was.as_ref()?;
                let the_same = self.lives.get(from).is_some_and(|live| live.key == sound.key);
                let there = self.lives.get(&sound.uuid).is_some_and(|live| live.key == sound.key);
                (the_same && !there).then(|| (from.clone(), sound.uuid.clone(), sound.decks.clone()))
            })
            .collect();
        let handed_over = !moves.is_empty();
        if handed_over {
            let mut taken_up = Vec::new();
            if let Ok(mut core) = self.core.lock() {
                for (from, to, decks) in &moves {
                    let source = core
                        .sources
                        .iter()
                        .position(|source| source.uuid == *from)
                        .map(|at| core.sources.remove(at));
                    if let Some(live) = self.lives.remove(from) {
                        taken_up.push((from.clone(), to.clone(), decks.clone(), live, source));
                    }
                }
                for (_, to, ..) in &taken_up {
                    core.sources.retain(|source| source.uuid != *to);
                    self.lives.remove(to);
                }
                for (_, to, decks, live, source) in &mut taken_up {
                    if let Some(mut source) = source.take() {
                        source.uuid.clone_from(to);
                        core.sources.push(source);
                    }
                    self.lives.insert(
                        to.clone(),
                        Live {
                            name: live.name.clone(),
                            key: live.key,
                            decks: decks.clone(),
                        },
                    );
                }
            }
            for (from, to, decks, ..) in &taken_up {
                // The strip goes with the sound where the strip it comes to
                // has none of its own: a card's strip is the card's, under
                // whichever of its inputs has its sound — the input that
                // had it removed, the card is heard on as it was set. (Its
                // solo with it. Where the other has a strip — the show's —
                // that one stands, and the solo was this one's.)
                // (Not after settings were loaded: the strip under that id
                // is then the show's — one it may have kept of an input it
                // no longer has — and not the one the sound was heard by.
                // The input it comes to is new to that show. Nor after a
                // scene was put in place, settings loaded or not.)
                let soloed = self.solos.remove(from);
                let seen = self.on_air.remove(from);
                self.on_air.remove(to);
                let in_the_show = self.loads_since_look == 0 && self.scenes_since_look == 0;
                if in_the_show && !self.has_strip(to) {
                    if let Some(strip) = self.config.strips.iter_mut().find(|strip| strip.uuid == *from) {
                        strip.uuid.clone_from(to);
                        strip.layers.clone_from(decks);
                        if soloed {
                            self.solos.insert(to.clone());
                        }
                        // What Audio Auto has seen of the card goes with
                        // its strip: switched Off by hand on air, it is not
                        // taken for newly on air under the other input.
                        if let Some(level) = seen {
                            self.on_air.insert(to.clone(), level);
                        }
                    }
                }
                self.frozen.remove(from);
            }
        }
        // (The sources left as they were since a load: the scene is there
        // now, and they are heard by their strips again.)
        let since_a_load = std::mem::take(&mut self.frozen);
        self.as_they_were.clear();
        // (The first look since a load, this one — whatever it finds, an
        // unchanged scene too: the inputs that have gone by now were the
        // show before's.)
        let after_a_load = std::mem::take(&mut self.loads_since_look) > 0;
        self.scenes_since_look = 0;
        // An older Nida's settings loaded with no scene — nothing was
        // looked over: the layers that were running are the show's, and
        // the strip under their ids is theirs as it says, On too.
        let mut as_the_file_says = false;
        for (uuid, they_say) in std::mem::take(&mut self.taken_at_load) {
            let Some(muted) = they_say else {
                continue;
            };
            // (Shown by other inputs now, or by none, that strip — one
            // carried — goes further down, and what is set here with it.)
            if let Some(strip) = self.config.strips.iter_mut().find(|s| s.uuid == uuid) {
                as_the_file_says |= strip.muted != muted;
                strip.muted = muted;
            }
        }
        for (uuid, its_own) in std::mem::take(&mut self.held) {
            let shown = sounds.iter().find(|s| s.uuid == uuid).map_or(&[][..], |s| &s.decks[..]);
            if held_stands(&self.config.strips, &its_own, shown) {
                self.config.strips.retain(|s| s.uuid != uuid);
                self.config.strips.push(its_own);
            }
        }
        // Each source's strip belongs to the layers showing it now — kept
        // current on every look, also when nothing else has changed: a strip
        // found at a load to be other layers' is this input's from here on.
        // (A capture card's strip is noted, under the layer that has its
        // sound now, as the one that had it last: `card_had`.)
        self.card_clock += 1;
        for sound in &sounds {
            if !is_source_strip(&sound.uuid) {
                self.card_had.insert(sound.uuid.clone(), self.card_clock);
                continue;
            }
            if let Some(strip) = self.config.strips.iter_mut().find(|s| s.uuid == sound.uuid) {
                if strip.layers != sound.decks {
                    strip.layers.clone_from(&sound.decks);
                }
            }
        }
        // Its strip there too: a show loaded over this one may not have it.
        // (And nothing handed over: the strip the sound was under is to be
        // looked at — carried, it goes.)
        let same = !handed_over
            && sounds.len() == self.lives.len()
            && sounds.iter().all(|s| {
                s.feed.is_none()
                    && self.has_strip(&s.uuid)
                    && self.lives.get(&s.uuid).is_some_and(|live| {
                        live.name == s.name && live.key == s.key && live.decks == s.decks
                    })
            });
        self.unsettled = None;
        self.named_now.clear();
        if same {
            self.carried.clear();
            // (What was left as it was since a load is heard by its strip.)
            if !since_a_load.is_empty() || as_the_file_says {
                self.apply();
            }
            return;
        }
        // A strip carried over a load — the settings loaded said nothing of
        // its source — stays with the layers it had: shown still by one of
        // them, it is the source's; else it was another input's, and goes
        // (a new input gets a new strip, below).
        for uuid in std::mem::take(&mut self.carried) {
            let goes_on = self.lives.get(&uuid).is_some_and(|live| {
                sounds
                    .iter()
                    .any(|s| s.uuid == uuid && s.decks.iter().any(|deck| live.decks.contains(deck)))
            });
            if !goes_on {
                self.config.strips.retain(|s| s.uuid != uuid);
            }
        }
        let default_send: Vec<String> =
            self.default_bus().map(str::to_string).into_iter().collect();
        let starts_off = self.config.live_starts_off;
        let mut made: Vec<&str> = Vec::new();
        for sound in &sounds {
            if self.has_strip(&sound.uuid) {
                continue;
            }
            made.push(&sound.uuid);
            // A new strip has seen nothing on air yet, whatever a strip of
            // that source's in the show before saw: its source on air now,
            // Audio Auto switches it on. Nor is it soloed.
            self.on_air.remove(&sound.uuid);
            self.solos.remove(&sound.uuid);
            self.config.strips.push(AudioStripConfig::new_live(
                sound.uuid.clone(),
                default_send.clone(),
                !starts_off,
                sound.decks.clone(),
            ));
        }
        // A source's own strip is found again when the source is shown
        // again — its level, sends, Audio Auto as they were set. Its On, its
        // solo and what Audio Auto knows of it go by the LAYERS showing it,
        // as they did when every layer had a strip of its own: a source
        // added to a show must never be heard the moment it is added,
        // because a strip of it was left On when it was last there. The
        // layers that showed a source all gone — from the scene, or for
        // others in one breath (a show opened, a remove and an add in one
        // go) — it is a new input. Whenever a layer stops showing a source
        // it is noted what the strip was then; shown anew by a layer that
        // showed it before — the show's own source, a removal undone — it
        // is as it was with that one; by layers that never did it starts
        // Off and not soloed (Audio Auto switches it on as it goes on air).
        let mut stopped: Vec<(String, String)> = Vec::new();
        let mut left: Vec<String> = Vec::new();
        for (uuid, live) in &self.lives {
            if !is_source_strip(uuid) {
                continue;
            }
            let now = sounds.iter().find(|s| s.uuid == *uuid).map_or(&[][..], |s| &s.decks[..]);
            stopped.extend(
                live.decks
                    .iter()
                    .filter(|deck| !now.contains(deck))
                    .map(|deck| (uuid.clone(), deck.clone())),
            );
            if !live.decks.iter().any(|deck| now.contains(deck)) {
                left.push(uuid.clone());
            }
        }
        // A source no layer shows any more: its strip is no layer's.
        for uuid in &left {
            if sounds.iter().any(|s| s.uuid == *uuid) {
                continue;
            }
            if let Some(strip) = self.config.strips.iter_mut().find(|s| s.uuid == *uuid) {
                strip.layers.clear();
            }
        }
        // (As the strip is now: so it was when the layer left — no command
        // has set it since, with its inputs not as the mixer saw them. But
        // not at the first look after a load of settings: an input that
        // goes then was the show before's, the strip now is this show's,
        // and what that input was is not this show's to remember — back
        // under its id, it is new here. A scene put in place with no
        // settings loaded is not that: the strip is the one the input
        // was heard by, and it is noted as ever.)
        for (uuid, deck) in &stopped {
            if after_a_load {
                continue;
            }
            if let Some(strip) = self.config.strips.iter().find(|s| s.uuid == *uuid) {
                let (muted, solo) = (strip.muted, self.solos.contains(uuid));
                self.note_shown_by(uuid, deck, muted, solo);
            }
        }
        for sound in &sounds {
            let comes = !self.lives.contains_key(&sound.uuid) || left.contains(&sound.uuid);
            // (A strip made new is as it was made: nothing is remembered of
            // it.)
            if !is_source_strip(&sound.uuid) || !comes || made.contains(&sound.uuid.as_str()) {
                continue;
            }
            // As remembered for one of these layers, else Off. (What was
            // remembered is used up.)
            let found = self.as_found_by(&sound.uuid, &sound.decks);
            if let Some(of_it) = self.shown_by.get_mut(&sound.uuid) {
                if let Some(at) = of_it.iter().rposition(|(deck, ..)| sound.decks.contains(deck)) {
                    of_it.remove(at);
                }
            }
            if let Some(strip) = self.config.strips.iter_mut().find(|s| s.uuid == sound.uuid) {
                // With Audio Auto its button waits for Audio Auto to have
                // seen these layers — in this same update, a moment on —
                // rather than be On for that moment where they are off air.
                strip.muted = found.muted || strip.auto;
            }
            if found.solo {
                self.solos.insert(sound.uuid.clone());
            } else {
                self.solos.remove(&sound.uuid);
            }
            // What Audio Auto saw of it was other layers': these are seen
            // for the first time, and its button put where it belongs.
            self.on_air.remove(&sound.uuid);
        }
        if let Ok(mut core) = self.core.lock() {
            // One no longer in the scene goes — and one whose receivers have
            // no sound: what its last receiver left would play on, and it
            // would pass for connected. Its solo is kept, for when its
            // sound is back: till then the headphones play the bus.
            core.sources.retain(|s| {
                !matches!(s.feed, Feed::Live(_))
                    || sounds.iter().any(|l| l.uuid == s.uuid && l.key != NO_FEED)
            });
            for sound in &sounds {
                let Some(feed) = &sound.feed else {
                    continue;
                };
                // A source's sound taken from another of its connections
                // — an input of it removed, whose own had brought it; a
                // connection whose sound stopped — in the same format:
                // the source on the mixing thread carries on with all it
                // holds, what is buffered of it, its delay and its
                // processing, and only what comes next comes from the
                // other. No gap in what is on air.
                let carries_on = is_source_strip(&sound.uuid)
                    && core.sources.iter_mut().any(|source| match &mut source.feed {
                        Feed::Live(input) if source.uuid == sound.uuid => {
                            input.carry_on_from(feed.rx.clone(), feed.rate, feed.channels)
                        }
                        _ => false,
                    });
                if carries_on {
                    continue;
                }
                core.sources.retain(|s| s.uuid != sound.uuid);
                let right = u16::from(feed.channels > 1);
                let input =
                    InputFeed::network(feed.rx.clone(), feed.rate, feed.channels, (0, right));
                core.sources
                    .push(Source::new(sound.uuid.clone(), Feed::Live(input)));
            }
        }
        self.lives = sounds
            .into_iter()
            .map(|s| {
                let live = Live {
                    name: s.name,
                    key: s.key,
                    decks: s.decks,
                };
                (s.uuid, live)
            })
            .collect();
        self.apply();
    }

    /// This frame's on-air level (0 to 1) of every source with Audio Auto,
    /// keyed by UUID, measured where it looks ([`AudioStripConfig::follow`]);
    /// missing is off air.
    ///
    /// Going on air presses the strip's On button, leaving releases it — the
    /// operator can still press it in between. A fade moves the level
    /// through the fade, so the sound fades with the picture: in as it
    /// starts, out until it is gone, and then the button is released. The
    /// first time a source is seen its button is put where it would have
    /// been switched to.
    pub fn set_on_air(&mut self, levels: HashMap<String, f32>) {
        let mut switched = false;
        let linked: Vec<&str> = self
            .config
            .inputs
            .iter()
            .filter(|i| i.deck.is_some())
            .map(|i| i.uuid.as_str())
            .collect();
        for strip in &mut self.config.strips {
            let follows_a_picture = self.clips.contains_key(&strip.uuid)
                || self.lives.contains_key(&strip.uuid)
                || linked.contains(&strip.uuid.as_str());
            if !strip.auto || !follows_a_picture {
                continue;
            }
            let now = levels.get(&strip.uuid).is_some_and(|l| *l > 0.0);
            let edge = self
                .on_air
                .get(&strip.uuid)
                .is_none_or(|l| (*l > 0.0) != now);
            if edge && strip.muted == now {
                strip.muted = !now;
                switched = true;
            }
        }
        self.on_air = levels;
        if switched {
            self.apply();
        } else {
            self.apply_gates();
        }
    }

    /// This frame's level (0 to 1) of every source a rundown step is fading
    /// out, keyed by UUID; missing is not faded. It scales the sound as an
    /// Audio Auto fade does — with it, for a source on air — whether the
    /// strip has Audio Auto or not: music on no screen fades out too.
    pub fn set_step_fades(&mut self, levels: HashMap<String, f32>) {
        if levels == self.step_fades {
            return;
        }
        self.step_fades = levels;
        self.apply_gates();
    }

    /// A source's rundown fade as last set, for tests.
    #[cfg(test)]
    pub(crate) fn step_fade(&self, uuid: &str) -> Option<f32> {
        self.step_fades.get(uuid).copied()
    }

    /// Take the sound of the apps the inputs name, each while it runs (see
    /// [`apps`]): tell the app sound thread which apps are wanted, and mix
    /// the sound it hands back — or stop mixing it when the app is let go.
    fn keep_apps(&mut self) {
        let wanted: Vec<apps::Want> = self
            .config
            .inputs
            .iter()
            .filter_map(|i| {
                let generation = self.apps_generation.get(&i.uuid).copied().unwrap_or(0);
                let muted = mutes_app(&self.config, self.solos.contains(&i.uuid), &i.uuid);
                i.app.clone().map(|app| (i.uuid.clone(), app, generation, muted))
            })
            .collect();
        self.apps.want(wanted);
        let events = self.apps.events();
        self.take_app_events(events);
    }

    /// Mix the sound the app sound thread hands back, stop mixing what it let
    /// go, and keep why any was refused.
    fn take_app_events(&mut self, events: Vec<apps::Event>) {
        let mut taken = false;
        for event in events {
            match event {
                apps::Event::Taken {
                    uuid,
                    app,
                    generation,
                    feed,
                } => {
                    // An input removed since it was asked for — or, a show
                    // loaded since, now another app's or another
                    // generation's — takes nothing.
                    if !self.is_current(&uuid, &app, generation) {
                        continue;
                    }
                    self.apps_refused.remove(&uuid);
                    // The tap's two channels: its device holds no others.
                    let source = InputFeed::new(feed.rx, feed.rate, feed.channels, 0, 1);
                    if let Ok(mut core) = self.core.lock() {
                        core.sources.retain(|s| s.uuid != uuid);
                        core.sources.push(Source::new(uuid, Feed::Input(source)));
                    }
                    taken = true;
                }
                apps::Event::Lost {
                    uuid,
                    app,
                    generation,
                } => {
                    // Only while the input is still that app's, that
                    // generation's: a show loaded since may have given its
                    // UUID to a microphone, or tapped it afresh.
                    if self.is_current(&uuid, &app, generation) {
                        self.apps_refused.remove(&uuid);
                        if let Ok(mut core) = self.core.lock() {
                            core.sources.retain(|s| s.uuid != uuid);
                        }
                    }
                }
                apps::Event::Refused {
                    uuid,
                    app,
                    generation,
                    why,
                } => {
                    if self.is_current(&uuid, &app, generation) {
                        self.apps_refused.insert(uuid, why);
                    }
                }
                apps::Event::Listed(apps) => self.running_apps = apps,
            }
        }
        if taken {
            self.apply();
        }
    }

    /// Whether the input `uuid` is still the app `app`'s sound, at
    /// `generation`.
    fn is_current(&self, uuid: &str, app: &str, generation: u64) -> bool {
        self.apps_generation.get(uuid).copied().unwrap_or(0) == generation
            && self
                .config
                .inputs
                .iter()
                .any(|i| i.uuid == uuid && i.app.as_deref() == Some(app))
    }

    /// Subscribe configured inputs to their devices, and release removed
    /// ones. A device that is not connected is looked for again every two
    /// seconds, so a USB mixer plugged in mid-show comes back by itself. A
    /// device not open is opened on a thread of its own — opening takes the
    /// OS ~0.1 s, and the show's frames do not wait — and its inputs taken
    /// as soon as it is open.
    pub fn connect_inputs(&mut self, capture: &mut crate::audio::AudioManager) {
        // Before the apps' sound is taken: the sound released with a
        // subscription is then always the device's, never an app's.
        self.release_inputs(|id, token| capture.unsubscribe_pcm(id, token));
        self.forget_lost_inputs(|id, token| capture.serves(id, token));
        self.keep_apps();
        self.keep_live_taps(capture);
        // An app's sound is taken by `keep_apps`, not through the capture
        // manager.
        let devices = self.config.inputs.iter().filter(|i| i.app.is_none()).count();
        if self.inputs.len() == devices {
            return;
        }
        if self.inputs_tried.is_some_and(|t| t.elapsed() < RETRY)
            && capture.landed() == self.inputs_landed
        {
            return;
        }
        self.inputs_tried = Some(Instant::now());
        self.inputs_landed = capture.landed();
        let pending: Vec<AudioInputConfig> = self
            .config
            .inputs
            .iter()
            .filter(|i| i.app.is_none() && !self.inputs.contains_key(&i.uuid))
            .cloned()
            .collect();
        for input in pending {
            let Some(id) = capture
                .devices()
                .iter()
                .find(|d| d.name == input.device)
                .map(|d| d.id)
            else {
                continue;
            };
            let Some(sub) = capture.subscribe_pcm_soon(id) else {
                continue;
            };
            log::info!(
                "Audio input '{}' on '{}' ({} Hz, {} ch)",
                input.name,
                input.device,
                sub.format.sample_rate,
                sub.format.channels
            );
            let feed = InputFeed::new(
                sub.receiver,
                sub.format.sample_rate,
                sub.format.channels,
                input.left,
                input.right,
            );
            if let Ok(mut core) = self.core.lock() {
                core.sources.retain(|s| s.uuid != input.uuid);
                core.sources
                    .push(Source::new(input.uuid.clone(), Feed::Input(feed)));
            }
            self.inputs.insert(
                input.uuid.clone(),
                LiveInput {
                    source_id: id,
                    token: sub.token,
                    rate: sub.format.sample_rate,
                    device: input.device.clone(),
                    left: input.left,
                    right: input.right,
                },
            );
        }
        self.apply();
    }

    /// Each live bus's mics (see [`AudioBusConfig::live`]): inputs on its
    /// own device sent to it — by bus UUID.
    fn live_direct(&self) -> Vec<(String, Vec<(AudioInputConfig, bool)>)> {
        self.config
            .buses
            .iter()
            .filter(|b| b.live)
            .filter_map(|bus| {
                let device = bus.device.as_deref()?;
                let strip = |i: &AudioInputConfig| self.config.strips.iter().find(|s| s.uuid == i.uuid);
                let on_device = || {
                    self.config
                        .inputs
                        .iter()
                        .filter(|i| i.app.is_none() && i.device == device)
                };
                let sent = |i: &AudioInputConfig| strip(i).is_some_and(|s| s.sends.contains(&bus.uuid));
                let kept = |i: &AudioInputConfig| {
                    strip(i).is_some_and(|s| !s.sends.contains(&bus.uuid) && s.sent_before.contains(&bus.uuid))
                };
                // Its mics: those sent to it, then — while there is room —
                // those whose send is off but kept (its settings saved): a send
                // turned off or on again is then only its gain, gliding in the
                // callback, not the device opened again (a gap for the whole
                // bus, a click as it went). Listed in the inputs' own order, so
                // a toggle never reorders them (another feed: the same reopen).
                let mut room = crate::audio::LIVE_MICS.saturating_sub(on_device().filter(|i| sent(i)).count());
                let chosen: std::collections::HashSet<&str> = on_device()
                    .filter(|i| {
                        if sent(i) {
                            return true;
                        }
                        if kept(i) && room > 0 {
                            room -= 1;
                            return true;
                        }
                        false
                    })
                    .map(|i| i.uuid.as_str())
                    .collect();
                let mics = on_device()
                    .filter(|i| chosen.contains(i.uuid.as_str()))
                    .map(|i| (i.clone(), !sent(i)))
                    .collect();
                Some((bus.uuid.clone(), mics))
            })
            .collect()
    }

    /// Keep each live bus's feed — its mics, straight from their capture
    /// (open already for the mics' own inputs) — taken again when its mics
    /// change, let go when it is no longer live. Played the usual way, and
    /// said once why, when its mics are not all on one 48 kHz capture or
    /// are more than [`crate::audio::LIVE_MICS`].
    fn keep_live_taps(&mut self, capture: &mut crate::audio::AudioManager) {
        let direct = self.live_direct();
        if direct.is_empty() && self.live_taps.is_empty() && self.live_refused.is_empty() {
            return;
        }
        let mut wanted: HashMap<String, LiveWanted> = HashMap::new();
        let mut refused: HashMap<String, String> = HashMap::new();
        for (bus, mics) in &direct {
            // A plug-in is not run in a device's callback (it may hang it).
            if self.config.buses.iter().any(|b| b.uuid == *bus && b.insert.is_some()) {
                refused.insert(bus.clone(), "it has an Audio Unit insert".to_string());
                continue;
            }
            // A mic only kept (its send off) never holds the bus back: left
            // out unless it can play here — connected, on the capture its sent
            // mics are on, on channels that capture has.
            let sent_on = mics
                .iter()
                .filter(|(_, kept)| !kept)
                .find_map(|(m, _)| self.inputs.get(&m.uuid).map(|live| live.source_id));
            let mics: Vec<&AudioInputConfig> = mics
                .iter()
                .filter(|(m, kept)| {
                    !kept
                        || self.inputs.get(&m.uuid).is_some_and(|live| {
                            sent_on.is_none_or(|s| s == live.source_id)
                                && capture
                                    .channels_of(live.source_id)
                                    .is_some_and(|ch| m.left.max(m.right) < ch)
                        })
                })
                .map(|(m, _)| m)
                .collect();
            let connected: Vec<(&AudioInputConfig, &LiveInput)> = mics
                .iter()
                .filter_map(|m| self.inputs.get(&m.uuid).map(|live| (*m, live)))
                .collect();
            if connected.is_empty() || connected.len() != mics.len() {
                continue;
            }
            let source = connected[0].1.source_id;
            if connected.iter().any(|(_, live)| live.source_id != source) {
                refused.insert(bus.clone(), "its mics are on more than one capture".to_string());
                continue;
            }
            if connected[0].1.rate != SAMPLE_RATE {
                refused.insert(
                    bus.clone(),
                    format!("its device runs at {} Hz, not {SAMPLE_RATE}", connected[0].1.rate),
                );
                continue;
            }
            if connected.len() > crate::audio::LIVE_MICS {
                refused.insert(bus.clone(), format!("it has more than {} mics", crate::audio::LIVE_MICS));
                continue;
            }
            let list = connected
                .iter()
                .map(|(m, _)| (m.uuid.clone(), (m.left, m.right)))
                .collect();
            wanted.insert(bus.clone(), (source, list));
        }
        if refused != self.live_refused {
            for (bus, why) in &refused {
                if self.live_refused.get(bus) != Some(why) {
                    log::warn!("Live bus {bus}: played the usual way — {why}");
                }
            }
            self.live_refused = refused;
        }
        // Let go of a feed no longer wanted, or whose mics changed.
        let stale: Vec<String> = self
            .live_taps
            .iter()
            .filter(|(bus, feed)| {
                wanted.get(*bus).is_none_or(|(source, list)| {
                    *source != feed.source_id
                        || list.len() != feed.mics.len()
                        || list.iter().zip(&feed.mics).any(|(a, b)| a.0 != b.0 || a.1 != b.1)
                })
            })
            .map(|(bus, _)| bus.clone())
            .collect();
        let mut changed = !stale.is_empty();
        for bus in stale {
            if let Some(feed) = self.live_taps.remove(&bus) {
                capture.unsubscribe_pcm(feed.source_id, feed.token);
            }
        }
        for (bus, (source, list)) in wanted {
            if self.live_taps.contains_key(&bus) {
                continue;
            }
            changed = true;
            let channels: Vec<(u16, u16)> = list.iter().map(|(_, c)| *c).collect();
            let Some(tap) = capture.subscribe_live(source, &channels) else {
                continue;
            };
            let mics = list
                .into_iter()
                .map(|(uuid, c)| (uuid, c, Arc::new(std::sync::atomic::AtomicU32::new(0))))
                .collect();
            self.live_taps.insert(
                bus,
                LiveBusFeed {
                    source_id: source,
                    token: tap.token,
                    frames: tap.frames,
                    counts: tap.counts,
                    mics,
                    control: Arc::default(),
                    rest: crossbeam_channel::bounded(live::LIVE_REST_FRAMES),
                },
            );
        }
        if changed {
            self.live_feeds_changed();
        }
    }

    /// A live bus's feed taken, let go or made anew: everything applied
    /// again — its mics' gains and processing before it plays, and the
    /// mixer's sender for the rest of the bus (a feed made anew under the
    /// same bus, its mics changed, has a new channel; the old sender, kept,
    /// sent the rest of the bus nowhere).
    fn live_feeds_changed(&mut self) {
        self.apply();
    }

    /// Drop the inputs whose subscription no longer runs (`serves` says
    /// not): their device was lost, unplugged (see
    /// `AudioManager::forget_lost`). Kept, such an input looked connected,
    /// silent, and was never subscribed again; dropped with its sound, it
    /// is looked for every [`RETRY`] and taken again once the device is back.
    fn forget_lost_inputs(
        &mut self,
        serves: impl Fn(crate::audio::AudioSourceId, crate::audio::PcmToken) -> bool,
    ) {
        let lost: Vec<String> = self
            .inputs
            .iter()
            .filter(|(_, live)| !serves(live.source_id, live.token))
            .map(|(uuid, _)| uuid.clone())
            .collect();
        if lost.is_empty() {
            return;
        }
        if let Ok(mut core) = self.core.lock() {
            core.sources.retain(|s| !lost.contains(&s.uuid));
        }
        for uuid in &lost {
            self.inputs.remove(uuid);
        }
    }

    /// Let go, through `unsubscribe`, of the device subscriptions — with
    /// their sound — whose input is no longer what was subscribed (removed,
    /// made an app's sound, or on another device or channels under the same
    /// UUID), and of those whose sound is no longer mixed: dropped since, as
    /// by a show loaded or the input removed, and the input perhaps brought
    /// straight back before this. Kept, such a subscription would make its
    /// input look connected, silent, and never be made again.
    fn release_inputs(
        &mut self,
        mut unsubscribe: impl FnMut(crate::audio::AudioSourceId, crate::audio::PcmToken),
    ) {
        let Ok(mut core) = self.core.lock() else {
            return;
        };
        let inputs = &self.config.inputs;
        let gone: Vec<String> = self
            .inputs
            .iter()
            .filter(|(uuid, live)| {
                core.source(uuid).is_none()
                    || !inputs.iter().any(|i| &i.uuid == *uuid && live.serves(i))
            })
            .map(|(uuid, _)| uuid.clone())
            .collect();
        if gone.is_empty() {
            return;
        }
        core.sources.retain(|s| !gone.contains(&s.uuid));
        drop(core);
        for uuid in gone {
            if let Some(live) = self.inputs.remove(&uuid) {
                unsubscribe(live.source_id, live.token);
            }
        }
    }

    /// Keep the buses' devices playing: say which are wanted (a missing one
    /// is looked for every [`RETRY`] on the device thread), and follow what
    /// plays. Called every frame; never waits on a device.
    pub fn poll_devices(&mut self) {
        self.take_listing();
        self.take_nida_install();
        self.track_live_levelers();
        self.take_insert_settings();
        let monitor = &self.config.monitor;
        let wanted: Vec<(String, String, u16)> = self
            .config
            .buses
            .iter()
            .filter_map(|b| {
                b.device
                    .clone()
                    .map(|d| (b.uuid.clone(), d, b.first_channel))
            })
            .chain(
                monitor
                    .device
                    .clone()
                    .map(|d| (MONITOR_KEY.to_string(), d, monitor.first_channel)),
            )
            .collect();
        // Each live bus, once its feed is taken.
        let shared = live_frames_shared(&self.config.buses);
        let mut lives: HashMap<String, outputs::LiveWant> = HashMap::new();
        for (bus, feed) in &self.live_taps {
            let bus_gain = Arc::clone(self.live_bus_gains.entry(bus.clone()).or_default());
            let frames = shared.get(bus).copied().unwrap_or(64);
            lives.insert(
                bus.clone(),
                outputs::LiveWant {
                    frames,
                    feed: feed.frames.clone(),
                    counts: Arc::clone(&feed.counts),
                    mics: feed
                        .mics
                        .iter()
                        .map(|(uuid, _, gain)| (uuid.clone(), Arc::clone(gain)))
                        .collect(),
                    bus_gain,
                    control: Arc::clone(&feed.control),
                    rest: feed.rest.1.clone(),
                },
            );
        }
        let posted: std::collections::HashSet<String> = lives.keys().cloned().collect();
        let wanted = wanted
            .into_iter()
            .map(|(key, device, first_channel)| {
                let ring = self.rings.entry(key.clone()).or_default().clone();
                let live = lives.remove(&key);
                outputs::Want {
                    key,
                    device,
                    first_channel,
                    ring,
                    live,
                }
            })
            .collect();
        self.outputs.want(wanted);
        if posted != self.live_posted {
            for bus in posted.difference(&self.live_posted) {
                log::info!("Audio bus {bus} plays live: its mics mixed in its device's callback");
            }
            self.live_posted = posted;
            self.apply();
        }
        if self.outputs.changed() {
            self.apply();
        }
    }

    /// Look for sound devices again (a USB interface plugged in).
    ///
    /// Listed on a thread of its own and taken in on a later frame: listing
    /// asks `CoreAudio` about every device, which with virtual devices
    /// installed takes a while, and waits for the microphone prompt while
    /// macOS has not decided.
    pub fn rescan_devices(&mut self) {
        if self.listing.is_some() {
            self.list_again = true;
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("audio-device-listing".into())
            .spawn(move || {
                let outputs = device::output_devices();
                let inputs = device::input_devices()
                    .into_iter()
                    .map(|(name, channels)| AudioInputDevice { name, channels })
                    .collect();
                let effects = plugins::installed_effects();
                let _ = tx.send((outputs, inputs, effects, crate::nida_audio::state()));
            });
        match spawned {
            Ok(_) => self.listing = Some(rx),
            Err(e) => log::warn!("Listing sound devices: {e}"),
        }
    }

    /// Take in a finished device listing (see [`Self::rescan_devices`]).
    fn take_listing(&mut self) {
        let Some(listing) = &self.listing else {
            return;
        };
        match listing.try_recv() {
            Ok((outputs, inputs, effects, nida_audio)) => {
                self.nida_audio = nida_audio;
                self.output_devices = outputs.iter().map(|(name, _)| name.clone()).collect();
                self.output_channels = outputs.into_iter().collect();
                self.input_devices = inputs;
                if *self.effects != effects {
                    self.effects = Arc::new(effects);
                }
                self.listing = None;
                self.outputs.retry_now();
                self.inputs_tried = None;
                if std::mem::take(&mut self.list_again) {
                    self.rescan_devices();
                }
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.listing = None,
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }

    /// Install Nida Audio (see [`crate::nida_audio`]): macOS asks for the
    /// Mac's password in a window of its own, for as long as it takes — on a
    /// thread, so no frame waits for it. How it ended is taken with
    /// [`Self::take_nida_audio_installed`]. Asked again while it is being
    /// installed: nothing more happens.
    pub fn install_nida_audio(&mut self) {
        self.install_nida_audio_with(|| {
            let ended = crate::nida_audio::install();
            (ended, crate::nida_audio::state())
        });
    }

    /// Whether Nida Audio is on this Mac, as last looked: no file is read.
    #[must_use]
    pub fn nida_audio_state(&self) -> crate::nida_audio::State {
        self.nida_audio
    }

    fn install_nida_audio_with(
        &mut self,
        install: impl FnOnce() -> (NidaAudioInstalled, crate::nida_audio::State) + Send + 'static,
    ) {
        if self.nida_installing.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("nida-audio-install".into())
            .spawn(move || {
                let _ = tx.send(install());
            });
        match spawned {
            Ok(_) => self.nida_installing = Some(rx),
            Err(e) => self.nida_installed = Some(Err(format!("Nida Audio: {e}"))),
        }
    }

    /// Take in an install that has ended, with what is on the Mac since.
    /// Called every frame; never waits. The sound devices are NOT listed
    /// again for it — the device is not there before the Mac is restarted,
    /// and a listing taken in has every bus try its device again: nothing
    /// of a running show's sound is touched by an install, or by a password
    /// not given.
    fn take_nida_install(&mut self) {
        let Some(installing) = &self.nida_installing else {
            return;
        };
        let (ended, state) = match installing.try_recv() {
            Ok(ended) => ended,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => (
                Err("Nida Audio: the install stopped without a word".into()),
                self.nida_audio,
            ),
        };
        self.nida_installing = None;
        self.nida_installed = Some(ended);
        self.nida_audio = state;
    }

    /// How an install of Nida Audio ended, once: for the app to say.
    pub fn take_nida_audio_installed(&mut self) -> Option<NidaAudioInstalled> {
        self.nida_installed.take()
    }

    /// A listing being made, as a thread makes it — for tests.
    #[cfg(test)]
    pub(crate) fn listing_for_tests(&mut self) -> std::sync::mpsc::Sender<DeviceListing> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.listing = Some(rx);
        tx
    }

    // ── Recordings and streams ──────────────────────────────────────

    /// Listen to a bus, for a recording or stream: 48 kHz stereo f32. The
    /// tap ends by itself when the receiver is dropped.
    pub fn tap(&self, bus: &str) -> Option<BusTap> {
        self.core.lock().ok()?.tap(bus)
    }

    /// End a tap from [`Self::tap`] now rather than on the next block.
    pub fn untap(&self, token: u64) {
        if let Ok(mut core) = self.core.lock() {
            core.untap(token);
        }
    }

    // ── Showing it ──────────────────────────────────────────────────

    /// Why `bus` does not play as set (see
    /// [`AudioBusSnapshot::device_note`]): set live and not taken live, why;
    /// then its device's own note.
    fn bus_note(&self, bus: &AudioBusConfig) -> Option<String> {
        let live = (bus.live && !self.live_posted.contains(&bus.uuid)).then(|| {
            self.live_refused.get(&bus.uuid).map_or_else(
                || "Live: waits for a mic on its own device sent to it".to_string(),
                |why| format!("Live refused ({why}): played the usual way"),
            )
        });
        let parts: Vec<String> = live
            .into_iter()
            .chain(self.outputs.note(&bus.uuid).map(str::to_string))
            .collect();
        (!parts.is_empty()).then(|| parts.join("; "))
    }

    /// Everything the UI and API show, meters included.
    pub fn snapshot(&self) -> AudioMixSnapshot {
        let Ok(core) = self.core.lock() else {
            return AudioMixSnapshot::default();
        };
        let meter_db = |m: [f32; 2]| [gain_to_db(m[0]), gain_to_db(m[1])];
        let buses = self
            .config
            .buses
            .iter()
            .map(|b| AudioBusSnapshot {
                peak_db: core
                    .bus(&b.uuid)
                    .map_or([-96.0; 2], |bus| meter_db(bus.held_peak)),
                dynamics: core.bus(&b.uuid).map_or_else(
                    || DynamicsSnapshot {
                        config: b.compressor,
                        limiter: Some(b.limiter),
                        ..DynamicsSnapshot::default()
                    },
                    |bus| bus.dynamics.snapshot(),
                ),
                config: b.clone(),
                device_ok: b.device.as_ref().map(|_| self.outputs.is_playing(&b.uuid)),
                device_note: b
                    .device
                    .as_ref()
                    .and_then(|_| self.bus_note(b)),
                live: b.live.then(|| {
                    self.live_posted.contains(&b.uuid) && self.outputs.is_playing_live(&b.uuid)
                }),
                insert_status: b.insert.as_ref().and(core.bus(&b.uuid)).and_then(|bus| {
                    let insert = bus.insert.as_ref()?;
                    let state = match insert.status.state() {
                        insert::InsertState::Loading => "loading",
                        insert::InsertState::Failed => "failed",
                        insert::InsertState::Playing if insert.bypass.load(Ordering::Relaxed) => {
                            "bypassed"
                        }
                        insert::InsertState::Playing => "playing",
                    };
                    Some(AudioInsertStatus {
                        state: state.into(),
                        why: insert.status.why(),
                        late_blocks: insert.status.late(),
                        latency_ms: insert.status.latency_ms(),
                    })
                }),
                meter_db: core
                    .bus(&b.uuid)
                    .map_or([-96.0; 2], |bus| meter_db(bus.meter())),
            })
            .collect();
        let strip = |uuid: &str| self.config.strips.iter().find(|s| s.uuid == uuid);
        let mut sources = Vec::new();
        let mut clips: Vec<(&String, &String)> = self
            .clips
            .iter()
            .map(|(uuid, (name, _))| (uuid, name))
            .collect();
        clips.sort_by(|a, b| a.1.cmp(b.1).then(a.0.cmp(b.0)));
        let mut lives: Vec<(&String, &Live)> = self.lives.iter().collect();
        lives.sort_by(|a, b| a.1.name.cmp(&b.1.name).then(a.0.cmp(b.0)));
        let kinds = clips
            .into_iter()
            .map(|(uuid, name)| {
                (
                    uuid.clone(),
                    name.clone(),
                    AudioSourceKind::Clip {
                        deck_uuid: uuid.clone(),
                    },
                )
            })
            .chain(lives.into_iter().map(|(uuid, live)| {
                (
                    uuid.clone(),
                    live.name.clone(),
                    AudioSourceKind::Live {
                        deck_uuid: live.decks.first().cloned().unwrap_or_default(),
                        also: live.decks.iter().skip(1).cloned().collect(),
                    },
                )
            }))
            .chain(self.config.inputs.iter().map(|i| {
                (
                    i.uuid.clone(),
                    i.name.clone(),
                    AudioSourceKind::Input {
                        device: i.device.clone(),
                        left: i.left,
                        right: i.right,
                        deck: i.deck.clone(),
                        app: i.app.clone(),
                    },
                )
            }));
        for (uuid, name, kind) in kinds {
            let Some(s) = strip(&uuid) else {
                continue;
            };
            let live = core.source(&uuid);
            sources.push(AudioSourceSnapshot {
                peak_db: live.map_or([-96.0; 2], |source| meter_db(source.held_peak)),
                dynamics: live.map_or_else(
                    || DynamicsSnapshot {
                        config: s.compressor,
                        low_cut: Some(s.low_cut),
                        gate: Some(s.gate),
                        eq: Some(s.eq),
                        de_esser: Some(s.de_esser),
                        leveler: Some(s.leveler),
                        ..DynamicsSnapshot::default()
                    },
                    |source| source.dynamics.snapshot(),
                ),
                uuid: uuid.clone(),
                name,
                kind,
                gain_db: s.gain_db,
                muted: s.muted,
                sends: s.sends.clone(),
                send_settings: s.send_settings.clone(),
                sent_before: s.sent_before.clone(),
                auto: s.auto,
                follow: s.follow.clone(),
                balance: s.balance,
                delay_ms: s.delay_ms,
                on_air: if s.auto {
                    self.on_air.get(&uuid).copied().unwrap_or(0.0)
                } else {
                    0.0
                },
                gate: live.map_or(0.0, |l| l.gate),
                solo: self.solos.contains(&uuid),
                live: live.is_some(),
                meter_db: live.map_or([-96.0; 2], |l| meter_db(l.meter())),
                signal_db: live.map_or([-96.0; 2], |l| meter_db(l.signal())),
                refused: self.apps_refused.get(&uuid).cloned(),
                echo: live.map_or_else(Vec::new, |l| {
                    l.echo
                        .iter()
                        .map(|p| {
                            let stats = p.stats();
                            AudioEchoSnapshot {
                                room: p.room.clone(),
                                delay_ms: stats.delay_ms,
                                removed_db: stats.removed_db,
                            }
                        })
                        .collect()
                }),
            });
        }
        let monitor = AudioMonitorSnapshot {
            config: self.config.monitor.clone(),
            device_ok: self
                .config
                .monitor
                .device
                .as_ref()
                .map(|_| self.outputs.is_playing(MONITOR_KEY)),
            device_note: self
                .config
                .monitor
                .device
                .as_ref()
                .and_then(|_| self.outputs.note(MONITOR_KEY).map(str::to_string)),
            soloing: core.soloing(),
            meter_db: meter_db(core.monitor.meter()),
        };
        AudioMixSnapshot {
            buses,
            sources,
            monitor,
            output_devices: self.output_devices.clone(),
            output_channels: self.output_channels.clone(),
            effects: Arc::clone(&self.effects),
            input_devices: self.input_devices.clone(),
            nida_audio: NidaAudioSnapshot {
                state: self.nida_audio,
                installing: self.nida_installing.is_some(),
            },
            apps: self.running_apps.clone(),
            stop_fade_secs: self.stop_fade_secs(),
            live_starts_off: self.config.live_starts_off,
            stopping: Vec::new(),
        }
    }

    // ── Applying settings to the mixing thread ──────────────────────

    /// Copy the settings onto the mixing thread's buses and sources.
    fn apply(&mut self) {
        // A new bus's processing is built here, before the mixer is held,
        // not inside it.
        let mut fresh: HashMap<String, Bus> = self
            .config
            .buses
            .iter()
            .filter(|cfg| !self.applied_buses.contains(&cfg.uuid))
            .map(|cfg| (cfg.uuid.clone(), Bus::new(cfg.uuid.clone())))
            .collect();
        self.applied_buses = self.config.buses.iter().map(|b| b.uuid.clone()).collect();
        // A bus whose insert changed gets its new one made here (its thread
        // starts loading the plug-in), before the mixer is held.
        let mut inserts: HashMap<String, Option<insert::Insert>> = HashMap::new();
        for cfg in &self.config.buses {
            let wanted = cfg.insert.as_ref().map(|i| &i.component);
            if self.remake_inserts || self.applied_inserts.get(&cfg.uuid) != wanted {
                let settings = cfg.insert.as_ref().and_then(|i| i.settings.as_deref()).and_then(|b64| {
                    use base64::Engine as _;
                    base64::engine::general_purpose::STANDARD.decode(b64).ok()
                });
                inserts.insert(
                    cfg.uuid.clone(),
                    wanted.map(|c| make_insert(&cfg.name, c, settings)),
                );
                // A new insert counts its settings changes from nought, and
                // the old one's window goes with it.
                self.insert_settings_seen.remove(&cfg.uuid);
                #[cfg(target_os = "macos")]
                au_editor::close(cfg.uuid.clone());
            }
        }
        // A bus gone (removed, or not in the show loaded): its insert's
        // window goes too.
        for uuid in self.applied_inserts.keys() {
            if !self.config.buses.iter().any(|b| b.uuid == *uuid) {
                self.insert_settings_seen.remove(uuid);
                #[cfg(target_os = "macos")]
                au_editor::close(uuid.clone());
            }
        }
        self.remake_inserts = false;
        self.applied_inserts = self
            .config
            .buses
            .iter()
            .filter_map(|b| Some((b.uuid.clone(), b.insert.as_ref()?.component.clone())))
            .collect();
        let mut let_go: Vec<insert::Insert> = Vec::new();
        // Each microphone's echo cancellers it does not have yet, made here
        // (up to a millisecond each), before the mixer is held.
        let echo_wanted = self.config.echo_wanted();
        let mut echo_made: HashMap<(String, String), echo::Canceller> = HashMap::new();
        if !echo_wanted.is_empty() {
            // One wanted again before the mixer let it go is kept from
            // here, so it is there when the mixer is held below.
            let missing: Vec<(String, String)> = match self.core.lock() {
                Ok(mut core) => {
                    let mut missing = Vec::new();
                    for (mic, room) in &echo_wanted {
                        let Some(source) = core.sources.iter_mut().find(|s| s.uuid == *mic) else {
                            continue;
                        };
                        match source.echo.iter_mut().find(|p| p.room == *room) {
                            Some(path) => path.wanted = true,
                            None => missing.push((mic.clone(), room.clone())),
                        }
                    }
                    missing
                }
                Err(_) => return,
            };
            for pair in missing {
                match echo::Canceller::new() {
                    Some(canceller) => {
                        log::info!(
                            "echo removal: input {} cleaned of bus {} ({})",
                            pair.0,
                            pair.1,
                            echo::Canceller::version()
                        );
                        echo_made.insert(pair, canceller);
                    }
                    None => {
                        if !self.echo_unavailable_logged {
                            self.echo_unavailable_logged = true;
                            log::warn!("echo removal: no echo canceller on this Mac; microphones go as they are");
                        }
                    }
                }
            }
        }
        let rooms: Vec<String> = self
            .config
            .buses
            .iter()
            .filter_map(|b| self.config.echo_room_of(b).map(str::to_string))
            .collect();
        let mics: Vec<String> = self.config.mics().map(|i| i.uuid.clone()).collect();
        let Ok(mut core) = self.core.lock() else {
            return;
        };
        let mut old: HashMap<String, Bus> = std::mem::take(&mut core.buses)
            .into_iter()
            .map(|b| (b.uuid.clone(), b))
            .collect();
        for cfg in &self.config.buses {
            let mut bus = old
                .remove(&cfg.uuid)
                .or_else(|| fresh.remove(&cfg.uuid))
                .unwrap_or_else(|| Bus::new(cfg.uuid.clone()));
            bus.gain_db = cfg.gain_db;
            bus.muted = cfg.muted;
            bus.delay_ms = cfg.delay_ms;
            bus.dynamics.configure(cfg.compressor, cfg.limiter);
            if let Some(fresh) = inserts.remove(&cfg.uuid) {
                let_go.extend(std::mem::replace(&mut bus.insert, fresh));
            }
            if let (Some(insert), Some(wanted)) = (&bus.insert, &cfg.insert) {
                insert.bypass.store(wanted.bypass, Ordering::Relaxed);
            }
            // A live bus's device is fed by its callback, not its ring —
            // once it plays live (refused, it plays its ring).
            let live = self.outputs.is_playing_live(&cfg.uuid);
            bus.outputs = match (&cfg.device, self.outputs.is_playing(&cfg.uuid) && !live) {
                (Some(_), true) => self.rings.get(&cfg.uuid).cloned().into_iter().collect(),
                _ => Vec::new(),
            };
            // Played live, the rest of the bus to its callback.
            bus.live = self
                .live_taps
                .get(&cfg.uuid)
                .filter(|_| live)
                .map(|feed| self::core::LiveSend {
                    mics: feed.mics.iter().map(|(uuid, _, _)| uuid.clone()).collect(),
                    tx: feed.rest.0.clone(),
                });
            if let Some(gain) = self.live_bus_gains.get(&cfg.uuid) {
                let g = if cfg.muted { 0.0 } else { db_to_gain(cfg.gain_db) };
                gain.store(g.to_bits(), Ordering::Relaxed);
            }
            // Echo removal on: its room. Off: the room kept while it fades
            // out (the mixer lets it go then). Another room: this one faded
            // out first, then that one in.
            match self.config.echo_room_of(cfg) {
                Some(room) if bus.echo_room.as_deref().is_none_or(|now| now == room) => {
                    bus.echo_room = Some(room.to_string());
                    bus.echo_on = true;
                    bus.echo_next = None;
                }
                Some(room) => {
                    bus.echo_on = false;
                    bus.echo_next = Some(room.to_string());
                }
                None => {
                    bus.echo_on = false;
                    bus.echo_next = None;
                }
            }
            // A room a bus removes the echo of: what it plays without its
            // microphones is heard for (its delay and gain carried on).
            if rooms.contains(&cfg.uuid) {
                bus.room.get_or_insert_with(RoomSound::default);
            } else {
                bus.room = None;
            }
            core.buses.push(bus);
        }
        for source in &mut core.sources {
            source.mic = mics.contains(&source.uuid);
            // Its echo paths: those still wanted kept (what they learnt
            // with them), the new ones added, starting from where its own
            // processing is (a leveler that has settled); the rest cross
            // back to the microphone as it is in the mixer, and go.
            for path in &mut source.echo {
                path.wanted = echo_wanted
                    .iter()
                    .any(|(mic, room)| *mic == source.uuid && *room == path.room);
            }
            for (mic, room) in echo_wanted.iter().filter(|(mic, _)| *mic == source.uuid) {
                if source.echo.iter().any(|p| p.room == *room) {
                    continue;
                }
                if let Some(canceller) = echo_made.remove(&(mic.clone(), room.clone())) {
                    let mut path = EchoPath::new(room.clone(), canceller);
                    path.chain = source.dynamics.clone();
                    source.echo.push(path);
                }
            }
            // Between a load and the mixer's look, a running source the
            // settings loaded do not have this input's strip for
            // (`frozen`) is left EXACTLY as the mixing thread has it — its
            // level, its sends and their points as they were made against
            // the buses before — not made anew from any strip against the
            // buses just loaded (a send "as its bus takes it" would follow
            // the new bus's point).
            let strip = if self.frozen.contains(&source.uuid) {
                None
            } else {
                self.config.strips.iter().find(|s| s.uuid == source.uuid)
            };
            if let Some(strip) = strip {
                source.gain_db = strip.gain_db;
                source.muted = strip.muted;
                source.balance = strip.balance;
                source.delay_ms = strip.delay_ms;
                source.dynamics.configure(&strip.processing());
                for path in &mut source.echo {
                    path.chain.configure(&strip.processing());
                }
                source.sends = strip
                    .sends
                    .iter()
                    .filter_map(|bus| self.config.buses.iter().find(|b| b.uuid == *bus))
                    .map(|bus| strip.send_to(bus))
                    .collect();
            }
            source.solo = self.solos.contains(&source.uuid);
        }
        let monitor = &self.config.monitor;
        core.monitor.gain_db = monitor.gain_db;
        core.monitor_listen.clone_from(&monitor.listen);
        core.monitor.outputs = match (&monitor.device, self.outputs.is_playing(MONITOR_KEY)) {
            (Some(_), true) => self.rings.get(MONITOR_KEY).cloned().into_iter().collect(),
            _ => Vec::new(),
        };
        drop(core);
        // An old insert's thread ends once its side here is gone.
        drop(let_go);
        drop(echo_made);
        self.apply_gates();
        self.apply_live_settings();
    }

    /// Each running insert's settings, as its thread last read them, into
    /// the show's bus (base64), for the show to save — only for the effect
    /// the bus still has.
    fn take_insert_settings(&mut self) {
        if self.applied_inserts.is_empty() {
            return;
        }
        // The statuses taken under the mixer's lock; their settings, which
        // may be large, read after it is let go.
        let statuses: Vec<(String, Arc<insert::InsertStatus>)> = match self.core.lock() {
            Ok(core) => core
                .buses
                .iter()
                .filter_map(|b| Some((b.uuid.clone(), Arc::clone(&b.insert.as_ref()?.status))))
                .collect(),
            Err(_) => return,
        };
        let mut taken: Vec<(String, Vec<u8>)> = Vec::new();
        for (uuid, status) in statuses {
            let seen = self.insert_settings_seen.entry(uuid.clone()).or_insert(0);
            if let Some(settings) = status.settings_since(seen) {
                taken.push((uuid, settings));
            }
        }
        for (uuid, settings) in taken {
            let running = self.applied_inserts.get(&uuid);
            if let Some(insert) = self
                .config
                .buses
                .iter_mut()
                .find(|b| b.uuid == uuid)
                .and_then(|b| b.insert.as_mut())
                .filter(|i| Some(&i.component) == running)
            {
                use base64::Engine as _;
                insert.settings = Some(base64::engine::general_purpose::STANDARD.encode(settings).into());
            }
        }
    }

    /// Each live bus's mics' leveler gains, as the mixer's own levelers for
    /// their strips have them now: where a live callback opened again
    /// starts riding (see `live::LiveControl::set_levelers`).
    fn track_live_levelers(&self) {
        if self.live_taps.is_empty() {
            return;
        }
        let Ok(core) = self.core.lock() else {
            return;
        };
        for feed in self.live_taps.values() {
            feed.control.set_levelers(feed.mics.iter().map(|(uuid, _, _)| {
                core.sources
                    .iter()
                    .find(|s| s.uuid == *uuid)
                    .map_or(f32::NAN, |s| s.dynamics.snapshot().leveler_gain_db)
            }));
        }
    }

    /// Each live bus's processing, as its mics' strips and its own: the
    /// callback takes it on its next call.
    fn apply_live_settings(&self) {
        for (bus, feed) in &self.live_taps {
            let mics = feed.mics.iter().map(|(uuid, _, _)| uuid.as_str());
            if let Some(settings) = live_settings(&self.config, bus, mics) {
                feed.control.set(&settings);
            }
        }
    }

    fn apply_gates(&mut self) {
        let Ok(mut core) = self.core.lock() else {
            return;
        };
        for source in &mut core.sources {
            // (Left as it is since a load, till the mixer has looked: its
            // fade where it was, too — not made anew by a strip that may
            // have no Audio Auto.)
            if self.frozen.contains(&source.uuid) {
                continue;
            }
            let strip = self.config.strips.iter().find(|s| s.uuid == source.uuid);
            // Only a level on its way somewhere scales the sound: a fade.
            // Steady on air or off, the On button decides.
            let level = self.on_air.get(&source.uuid).copied().unwrap_or(0.0);
            let auto = if strip.is_some_and(|s| s.auto) && level > 0.0 && level < 1.0 {
                level
            } else {
                1.0
            };
            // A rundown step fading it out, on top.
            let step = self
                .step_fades
                .get(&source.uuid)
                .copied()
                .unwrap_or(1.0)
                .clamp(0.0, 1.0);
            source.gate = auto * step;
            // A live bus's mic: its gain as the bus's callback reads it — its
            // send's level, and the fader (unless the send is before it), On,
            // Audio Auto's fade and a rundown step's.
            let on = if source.muted { 0.0 } else { source.gate.clamp(0.0, 1.0) };
            for (bus, feed) in &self.live_taps {
                let g = source.sends.iter().find(|s| s.bus == *bus).map_or(0.0, |send| {
                    let fader = if send.pre { 1.0 } else { db_to_gain(source.gain_db) };
                    send.gain * fader * on
                });
                for (uuid, _, gain) in &feed.mics {
                    if *uuid == source.uuid {
                        gain.store(g.to_bits(), Ordering::Relaxed);
                    }
                }
            }
            // A clip playing is decoded heard or not: its meter shows what it
            // plays while nobody hears it — sent nowhere, muted, held down —
            // and it is heard at once when let through, nothing to catch up.
            if let Feed::Clip(shared) = &source.feed {
                shared.set_wanted(true);
            }
        }
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Mix a block every 10 ms, on the wall clock.
///
/// Recordings count time in samples, so the mix must produce exactly 48 000 a
/// second however the thread is scheduled: a late wake mixes the blocks it
/// owes at once. Only after a stall longer than a tenth of a second does it
/// give the time up rather than burst.
fn run_mixer(core: &Mutex<MixCore>, stop: &AtomicBool) {
    let block = Duration::from_secs_f64(BLOCK_FRAMES as f64 / f64::from(SAMPLE_RATE));
    let mut next = Instant::now();
    while !stop.load(Ordering::Acquire) {
        if let Ok(mut core) = core.lock() {
            // Behind before mixing, not after: what the processing held is
            // dropped before it could go out (see `MixCore::skipped`).
            let now = Instant::now();
            if next + Duration::from_millis(100) < now {
                // Too far behind to catch up block by block: jump ahead by
                // whole blocks — the part of one left over stays owed, so
                // jumps add up to the time they jumped — and tell the taps
                // open now, with the mixer still held, what was jumped over
                // (see `MixCore::skipped`): a tap opened after a jump owes
                // nothing for it.
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Positive and small.
                let blocks = ((now - next).as_secs_f64() / block.as_secs_f64()) as u32;
                core.skipped(u64::from(blocks), next);
                next += block * blocks;
            }
            core.process_block();
            next += block;
        } else {
            next += block;
        }
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        }
    }
}

/// Whether the app an input takes is muted on the Mac's own speakers while
/// tapped: while Nida plays it — its strip sending it to a bus there is, or
/// it soloed to the monitor. Sent nowhere, the app plays as it would without
/// Nida (Safari was silent while Nida ran, Max5). Its strip off — by hand or
/// Audio Auto — keeps it muted: off is silence, not the app's own speakers.
/// With no strip of its own its sound keeps the routing it had, so it stays
/// muted too (Codex).
///
/// A send turned on reaches the mix at once and the mute a moment later,
/// on the app sound thread: for that moment the app is heard twice.
fn mutes_app(config: &AudioMixConfig, soloed: bool, input: &str) -> bool {
    let Some(strip) = config.strips.iter().find(|s| s.uuid == input) else {
        return true;
    };
    soloed
        || strip
            .sends
            .iter()
            .any(|send| config.buses.iter().any(|bus| &bus.uuid == send))
}

#[cfg(test)]
mod tests {

    /// An app is muted on the Mac's speakers while Nida plays it — its strip
    /// sending it to a bus, its strip off too, or soloed — and keeps them
    /// when it is sent nowhere, or only to a bus no longer there. With no
    /// strip it keeps the routing it had: muted.
    #[test]
    fn an_app_is_muted_only_while_nida_plays_it() {
        let strip = |uuid: &str, sends: &[&str], muted: bool| -> AudioStripConfig {
            serde_json::from_value(serde_json::json!({
                "uuid": uuid,
                "sends": sends,
                "muted": muted,
            }))
            .expect("a strip as a show keeps it")
        };
        let mut config = AudioMixConfig::with_master();
        let bus = config.buses[0].uuid.clone();
        config.strips = vec![
            strip("zoom", &[&bus], false),
            strip("zoom-off", &[&bus], true),
            strip("safari", &[], false),
            strip("gone-bus", &["no-such-bus"], false),
        ];
        assert!(mutes_app(&config, false, "zoom"));
        assert!(mutes_app(&config, false, "zoom-off"), "off is silence");
        assert!(!mutes_app(&config, false, "safari"), "sent nowhere: its own speakers");
        assert!(mutes_app(&config, true, "safari"), "soloed: heard on the monitor");
        assert!(!mutes_app(&config, false, "gone-bus"), "a bus no longer there");
        assert!(mutes_app(&config, false, "no-strip"), "its routing as it was");
    }

    /// A Reset input reopens the devices the inputs taken with its deck
    /// listen to — once each — and no other's.
    #[test]
    fn a_decks_sound_is_found_by_the_inputs_taken_with_it() {
        let mut engine = AudioEngine::new();
        let mut capture = crate::audio::AudioManager::listing(&["USB Capture HDMI", "Mic"]);
        let _hdmi = capture.open_for_test(0, "USB Capture HDMI");
        let _mic = capture.open_for_test(1, "Mic");
        engine.add_input_of_deck("Magewell 1-2", "USB Capture HDMI", (0, 1), "deck-a");
        engine.add_input_of_deck("Magewell 3", "USB Capture HDMI", (2, 2), "deck-a");
        engine.add_input_of_deck("Mic", "Mic", (0, 1), "deck-b");
        engine.connect_inputs(&mut capture);
        assert_eq!(engine.devices_of_deck("deck-a"), [0]);
        assert_eq!(engine.devices_of_deck("deck-b"), [1]);
        assert!(engine.devices_of_deck("deck-c").is_empty());
    }

    /// Asked to list the devices while a listing is being made: listed
    /// again once it is in.
    #[test]
    fn devices_asked_for_during_a_listing_are_listed_again_after_it() {
        let mut engine = AudioEngine::new();
        let tx = engine.listing_for_tests();
        engine.rescan_devices();
        assert!(engine.list_again, "noted while the listing is made");
        tx.send((
            Vec::new(),
            Vec::new(),
            Vec::new(),
            crate::nida_audio::State::default(),
        ))
        .expect("sent");
        engine.take_listing();
        assert!(!engine.list_again);
        assert!(engine.listing.is_some(), "listed again");
    }

    /// Nida Audio is installed on a thread of its own — macOS waits there
    /// for the Mac's password — and no frame waits for it: the mixer says it
    /// is being installed, a second ask does nothing, and when it has ended
    /// the app is told once and the state shown is what is on the Mac since.
    /// The sound devices are not listed again for it: a listing has every
    /// bus try its device again, and an install — or a password not given —
    /// touches nothing of a running show's sound.
    #[test]
    fn nida_audio_is_installed_off_the_frames_thread_and_said_once() {
        let mut engine = AudioEngine::new();
        assert!(!engine.snapshot().nida_audio.installing);
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        engine.install_nida_audio_with(move || {
            count.fetch_add(1, Ordering::SeqCst);
            wait.recv().expect("let go");
            (
                Ok(crate::nida_audio::Outcome::Installed),
                crate::nida_audio::State::Installed,
            )
        });
        engine.install_nida_audio_with(|| unreachable!("asked for twice"));
        engine.take_nida_install();
        assert!(engine.snapshot().nida_audio.installing, "the password is being asked for");
        assert_eq!(engine.take_nida_audio_installed(), None);
        assert_eq!(engine.nida_audio_state(), crate::nida_audio::State::NotInThisBuild);
        go.send(()).expect("let go");
        let began = std::time::Instant::now();
        while engine.snapshot().nida_audio.installing {
            assert!(began.elapsed() < std::time::Duration::from_secs(10), "it never ended");
            std::thread::sleep(std::time::Duration::from_millis(2));
            engine.take_nida_install();
        }
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        assert_eq!(
            engine.take_nida_audio_installed(),
            Some(Ok(crate::nida_audio::Outcome::Installed))
        );
        assert_eq!(engine.take_nida_audio_installed(), None, "said once");
        assert_eq!(engine.snapshot().nida_audio.state, crate::nida_audio::State::Installed);
        assert!(
            engine.listing.is_none() && !engine.list_again,
            "the sound devices are not listed again for it"
        );
        // One that could not be made is said too, and the state is what is
        // on the Mac then.
        engine.install_nida_audio_with(|| (Err("no".into()), crate::nida_audio::State::Differs));
        let began = std::time::Instant::now();
        while engine.nida_installed.is_none() {
            assert!(began.elapsed() < std::time::Duration::from_secs(10), "it never ended");
            std::thread::sleep(std::time::Duration::from_millis(2));
            engine.take_nida_install();
        }
        assert_eq!(engine.take_nida_audio_installed(), Some(Err("no".into())));
        assert_eq!(engine.nida_audio_state(), crate::nida_audio::State::Differs);
        assert!(engine.listing.is_none() && !engine.list_again);
    }

    /// Nida's own loopback added as an input is sent nowhere — sent to the
    /// bus that plays on it, the bus would hear itself; any other device's
    /// input goes to the first bus as ever.
    #[test]
    fn nidas_own_loopback_added_as_an_input_is_sent_nowhere() {
        let mut engine = AudioEngine::new();
        let looped = engine.add_device_input("Loop", "Nida Audio", 0, 1, None);
        let second = engine.add_device_input("Loop 2", "Nida Audio 2", 0, 1, None);
        let mic = engine.add_device_input("Mic", "Scarlett Solo 4th Gen", 0, 1, None);
        let sends = |uuid: &str| {
            engine
                .config
                .strips
                .iter()
                .find(|s| s.uuid == uuid)
                .expect("its strip")
                .sends
                .clone()
        };
        assert!(sends(&looped).is_empty(), "{:?}", sends(&looped));
        assert!(sends(&second).is_empty());
        assert_eq!(sends(&mic).len(), 1, "a microphone goes to the first bus");
    }
    use super::*;

    /// A mixer held up too long to catch up block by block jumps ahead, and
    /// a recording's tap is told what was jumped over: its sound would
    /// otherwise come early by that much for the rest of the take.
    #[test]
    fn a_mixer_held_up_tells_its_taps_what_it_jumped_over() {
        let mut core = MixCore::default();
        core.buses.push(Bus::new("master"));
        let tap = core.tap("master").expect("bus");
        let core = Arc::new(Mutex::new(core));
        let stop = Arc::new(AtomicBool::new(false));
        let running = {
            let (core, stop) = (core.clone(), stop.clone());
            std::thread::spawn(move || run_mixer(&core, &stop))
        };
        std::thread::sleep(Duration::from_millis(50));
        {
            let _held = core.lock().unwrap();
            std::thread::sleep(Duration::from_millis(400));
        }
        std::thread::sleep(Duration::from_millis(50));
        stop.store(true, Ordering::Release);
        running.join().unwrap();
        let lost = tap.lost_samples.load(Ordering::Relaxed) as f64 / 2.0 / f64::from(SAMPLE_RATE);
        let made = tap.receiver.try_iter().map(|c| c.samples.len()).sum::<usize>() as f64
            / 2.0
            / f64::from(SAMPLE_RATE);
        assert!(lost > 0.25, "about 0.4 s jumped over, {lost:.3} s told");
        assert!(
            (made + lost - 0.5).abs() < 0.1,
            "made {made:.3} s + lost {lost:.3} s should be the half second that passed"
        );
    }

    /// The sound handed back for an input is mixed only while the input
    /// still names that app — a show loaded since may have given its UUID to
    /// another; a refusal is kept for the strip until the sound is taken.
    /// PowerPoint's sound taken for a PowerPoint input: switched with that
    /// picture (Audio Auto, off until it is on air), and gone with it.
    #[test]
    fn an_apps_sound_for_an_input_goes_with_its_picture() {
        let mut engine = AudioEngine::with_parts(
            Box::new(|_: &str, _: u16, _: Arc<OutputRing>| Err(anyhow::anyhow!("no devices here"))),
            Box::new(OneApp(Arc::new(AtomicBool::new(false)))),
        );
        let uuid =
            engine.add_app_input_of("PowerPoint", "com.microsoft.Powerpoint", Some("deck0001"));
        let input = engine
            .config()
            .inputs
            .iter()
            .find(|i| i.uuid == uuid)
            .unwrap();
        assert_eq!(input.deck.as_deref(), Some("deck0001"));
        assert_eq!(input.app.as_deref(), Some("com.microsoft.Powerpoint"));
        let strip = engine
            .config()
            .strips
            .iter()
            .find(|s| s.uuid == uuid)
            .unwrap();
        assert!(strip.auto && strip.muted);
        engine.remove_inputs_of_deck("deck0001");
        assert!(!engine.config().inputs.iter().any(|i| i.uuid == uuid));
    }

    #[test]
    fn app_sound_is_mixed_only_for_the_app_its_input_names() {
        let mut engine = AudioEngine::with_parts(
            Box::new(|_: &str, _: u16, _: Arc<OutputRing>| Err(anyhow::anyhow!("no devices here"))),
            Box::new(OneApp(Arc::new(AtomicBool::new(false)))),
        );
        let uuid = engine.add_app_input("Teams", "com.microsoft.teams2");
        let feed = || {
            let (_tx, rx) = crossbeam_channel::bounded(1);
            LiveFeed {
                rx,
                rate: 48_000,
                channels: 2,
            }
        };
        let live = |engine: &AudioEngine| {
            engine
                .snapshot()
                .sources
                .iter()
                .find(|s| s.uuid == uuid)
                .is_some_and(|s| s.live)
        };
        let refused = |engine: &AudioEngine| {
            engine
                .snapshot()
                .sources
                .iter()
                .find(|s| s.uuid == uuid)
                .and_then(|s| s.refused.clone())
        };
        engine.take_app_events(vec![apps::Event::Taken {
            uuid: uuid.clone(),
            app: "us.zoom.xos".into(),
            generation: 0,
            feed: feed(),
        }]);
        assert!(!live(&engine), "another app's sound is not this input's");

        engine.take_app_events(vec![apps::Event::Refused {
            uuid: uuid.clone(),
            app: "com.microsoft.teams2".into(),
            generation: 0,
            why: "the tap was refused (status 1)".into(),
        }]);
        assert_eq!(refused(&engine).as_deref(), Some("the tap was refused (status 1)"));

        engine.take_app_events(vec![apps::Event::Taken {
            uuid: uuid.clone(),
            app: "com.microsoft.teams2".into(),
            generation: 0,
            feed: feed(),
        }]);
        assert!(live(&engine), "its own app's sound is mixed");
        assert_eq!(refused(&engine), None, "and the refusal forgotten");
    }

    /// A show loaded that gives an app input's UUID to a microphone stops
    /// the app's sound at once and forgets its refusal; the app sound
    /// thread's late word that the app was let go leaves the microphone be.
    #[test]
    fn a_show_loaded_over_an_apps_sound_stops_it_and_spares_what_replaced_it() {
        let mut engine = AudioEngine::with_parts(
            Box::new(|_: &str, _: u16, _: Arc<OutputRing>| Err(anyhow::anyhow!("no devices here"))),
            Box::new(OneApp(Arc::new(AtomicBool::new(false)))),
        );
        let uuid = engine.add_app_input("zoom.us", "us.zoom.xos");
        let (_tx, rx) = crossbeam_channel::bounded(1);
        engine.take_app_events(vec![apps::Event::Taken {
            uuid: uuid.clone(),
            app: "us.zoom.xos".into(),
            generation: 0,
            feed: LiveFeed {
                rx,
                rate: 48_000,
                channels: 2,
            },
        }]);
        engine.apps_refused.insert(uuid.clone(), "old".into());
        let live = |engine: &AudioEngine| {
            engine
                .core
                .lock()
                .unwrap()
                .sources
                .iter()
                .any(|s| s.uuid == uuid)
        };
        assert!(live(&engine));

        // The same UUID, now a microphone.
        let mut show = engine.config().clone();
        let input = show.inputs.iter_mut().find(|i| i.uuid == uuid).unwrap();
        input.app = None;
        input.device = "USB Mixer".into();
        engine.load(show);
        assert!(!live(&engine), "the app's sound stops on load");
        assert!(engine.apps_refused.is_empty(), "its refusal is forgotten");

        // The microphone's own sound, then the thread's late word.
        engine.core.lock().unwrap().sources.push(Source::new(
            uuid.clone(),
            Feed::Fifo(Arc::new(Mutex::new(std::collections::VecDeque::new()))),
        ));
        engine.take_app_events(vec![apps::Event::Lost {
            uuid: uuid.clone(),
            app: "us.zoom.xos".into(),
            generation: 0,
        }]);
        assert!(live(&engine), "the microphone keeps its sound");
    }

    /// A stand-in for the system's taps: one app, which a test can quit.
    struct OneApp(Arc<AtomicBool>);

    /// An app tapped by [`OneApp`]: it makes no sound, but keeps its channel
    /// open as a real tap does.
    struct Tapped(#[allow(dead_code)] crossbeam_channel::Sender<crate::audio::PcmChunk>);

    impl apps::Taken for Tapped {
        fn failed(&self) -> bool {
            false
        }

        fn set_muted(&mut self, _muted: bool) -> anyhow::Result<()> {
            Ok(())
        }
    }

    impl apps::Taps for OneApp {
        fn processes(&mut self) -> Vec<(u32, String, bool)> {
            if self.0.load(Ordering::Relaxed) {
                vec![(5, "us.zoom.xos".into(), true)]
            } else {
                Vec::new()
            }
        }

        fn name(&mut self, _bundle_id: &str) -> String {
            "zoom.us".into()
        }

        fn take(
            &mut self,
            _bundle_id: &str,
            _processes: &[u32],
            _muted: bool,
        ) -> anyhow::Result<(Box<dyn apps::Taken>, LiveFeed)> {
            let (tx, rx) = crossbeam_channel::bounded(8);
            Ok((
                Box::new(Tapped(tx)),
                LiveFeed {
                    rx,
                    rate: 48_000,
                    channels: 2,
                },
            ))
        }
    }

    /// An app's sound is an input like a microphone, kept with the show: its
    /// app named, its device the tap's. The mixer takes its sound once the
    /// app is tapped and lets it go when the app quits; the apps are listed.
    #[test]
    fn an_apps_sound_is_mixed_while_the_app_runs() {
        let running = Arc::new(AtomicBool::new(true));
        let mut engine = AudioEngine::with_parts(
            Box::new(|_: &str, _: u16, _: Arc<OutputRing>| Err(anyhow::anyhow!("no devices here"))),
            Box::new(OneApp(running.clone())),
        );
        let uuid = engine.add_app_input("zoom.us", "us.zoom.xos");
        let input = engine.config().inputs.iter().find(|i| i.uuid == uuid).unwrap();
        assert_eq!(input.app.as_deref(), Some("us.zoom.xos"));
        assert_eq!(input.device, "App sound: us.zoom.xos");
        let saved: AudioMixConfig =
            serde_json::from_str(&serde_json::to_string(engine.config()).unwrap()).unwrap();
        assert_eq!(
            saved.inputs.iter().find(|i| i.uuid == uuid).unwrap().app.as_deref(),
            Some("us.zoom.xos"),
            "kept with the show"
        );

        assert!(mixed(&mut engine, &uuid, true), "mixed once the app is tapped");
        assert_eq!(
            engine.snapshot().apps.first().map(|a| a.name.as_str()),
            Some("zoom.us"),
            "the apps listed"
        );
        running.store(false, Ordering::Relaxed);
        assert!(mixed(&mut engine, &uuid, false), "let go when the app quits");
    }

    /// Whether the input `uuid`'s sound comes to be mixed (`live`) or not,
    /// within a few seconds, the app sound thread heard meanwhile.
    fn mixed(engine: &mut AudioEngine, uuid: &str, live: bool) -> bool {
        let until = Instant::now() + Duration::from_secs(6);
        while Instant::now() < until {
            engine.keep_apps();
            let now = engine
                .snapshot()
                .sources
                .iter()
                .find(|s| s.uuid == uuid)
                .is_some_and(|s| s.live);
            if now == live {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// A show loaded without an app's sound, and the first show straight
    /// back — before the app sound thread heard — mixes it again: the app is
    /// tapped afresh, not left held with its sound gone.
    #[test]
    fn an_apps_sound_dropped_by_a_show_load_comes_back_with_the_show() {
        let mut engine = AudioEngine::with_parts(
            Box::new(|_: &str, _: u16, _: Arc<OutputRing>| Err(anyhow::anyhow!("no devices here"))),
            Box::new(OneApp(Arc::new(AtomicBool::new(true)))),
        );
        let uuid = engine.add_app_input("zoom.us", "us.zoom.xos");
        assert!(mixed(&mut engine, &uuid, true), "mixed once the app is tapped");

        let show = engine.config().clone();
        let mut without = show.clone();
        without.inputs.retain(|i| i.uuid != uuid);
        engine.load(without);
        assert!(!has_sound(&engine, &uuid), "its sound stops with the show");
        engine.load(show);
        assert!(mixed(&mut engine, &uuid, true), "and comes back with the first");
    }

    /// A tap handed back late — made before a show load dropped the input's
    /// sound and brought the input back — is not mixed: the app sound thread
    /// is about to let it go, and tap the app afresh.
    #[test]
    fn a_tap_from_before_a_show_load_is_not_mixed() {
        let mut engine = AudioEngine::with_parts(
            Box::new(|_: &str, _: u16, _: Arc<OutputRing>| Err(anyhow::anyhow!("no devices here"))),
            Box::new(OneApp(Arc::new(AtomicBool::new(false)))),
        );
        let uuid = engine.add_app_input("zoom.us", "us.zoom.xos");
        let show = engine.config().clone();
        let mut without = show.clone();
        without.inputs.retain(|i| i.uuid != uuid);
        engine.load(without);
        engine.load(show);
        let taken = |generation| {
            let (_tx, rx) = crossbeam_channel::bounded(1);
            apps::Event::Taken {
                uuid: uuid.clone(),
                app: "us.zoom.xos".into(),
                generation,
                feed: LiveFeed {
                    rx,
                    rate: 48_000,
                    channels: 2,
                },
            }
        };
        engine.take_app_events(vec![taken(0)]);
        assert!(!has_sound(&engine, &uuid), "the old tap is not mixed");
        engine.take_app_events(vec![taken(1)]);
        assert!(has_sound(&engine, &uuid), "the fresh one is");
    }

    /// An input given to another app by a show loaded forgets the first
    /// app's refusal: the second, not running, says "not running", not why
    /// the first was not taken.
    #[test]
    fn another_app_under_an_input_does_not_inherit_its_refusal() {
        let mut engine = AudioEngine::with_parts(
            Box::new(|_: &str, _: u16, _: Arc<OutputRing>| Err(anyhow::anyhow!("no devices here"))),
            Box::new(OneApp(Arc::new(AtomicBool::new(false)))),
        );
        let uuid = engine.add_app_input("zoom.us", "us.zoom.xos");
        engine.take_app_events(vec![apps::Event::Refused {
            uuid: uuid.clone(),
            app: "us.zoom.xos".into(),
            generation: 0,
            why: "the tap was refused (status 1)".into(),
        }]);
        let mut show = engine.config().clone();
        let input = show.inputs.iter_mut().find(|i| i.uuid == uuid).unwrap();
        input.app = Some("com.microsoft.teams2".into());
        input.device = crate::audio::app_sound::device_name("com.microsoft.teams2");
        engine.load(show);
        let refused = engine
            .snapshot()
            .sources
            .iter()
            .find(|s| s.uuid == uuid)
            .and_then(|s| s.refused.clone());
        assert_eq!(refused, None);
    }

    /// A microphone whose sound went and that was brought straight back,
    /// before the next frame — removed, or left out of a show while the
    /// clips changed — is subscribed afresh: its subscription is let go.
    #[test]
    fn a_microphone_removed_and_brought_straight_back_is_subscribed_afresh() {
        let ways: [fn(&mut AudioEngine, &str); 2] = [
            |engine, uuid| engine.remove_input(uuid).expect("input"),
            |engine, uuid| {
                let mut without = engine.config().clone();
                without.inputs.retain(|i| i.uuid != uuid);
                engine.load(without);
                engine.sync_clips(vec![ClipSource {
                    deck_uuid: "clip0001".into(),
                    name: "intro.mp4".into(),
                    shared: Arc::new(ClipAudioShared::default()),
                }]);
            },
        ];
        for (n, gone) in ways.into_iter().enumerate() {
            let mut engine = AudioEngine::with_parts(
                Box::new(|_: &str, _: u16, _: Arc<OutputRing>| {
                    Err(anyhow::anyhow!("no devices here"))
                }),
                Box::new(OneApp(Arc::new(AtomicBool::new(false)))),
            );
            let uuid = engine.add_input("Lectern", "USB Mixer", 0, 1);
            subscribed(&mut engine, &uuid, 7);
            let saved = engine.config().clone();
            gone(&mut engine, &uuid);
            assert!(!has_sound(&engine, &uuid), "way {n}: its sound went");
            engine.load(saved);
            let mut let_go = Vec::new();
            engine.release_inputs(|_, token| let_go.push(token));
            assert_eq!(let_go, [7], "way {n}: its subscription is let go");
            assert!(!engine.inputs.contains_key(&uuid), "way {n}: to be made afresh");
        }
    }

    /// The input `uuid` as a microphone subscribed under `token`, its sound
    /// mixed — standing in for [`AudioEngine::connect_inputs`], which needs
    /// the devices.
    fn subscribed(engine: &mut AudioEngine, uuid: &str, token: u64) {
        let input = engine
            .config()
            .inputs
            .iter()
            .find(|i| i.uuid == uuid)
            .expect("input")
            .clone();
        let (_tx, rx) = crossbeam_channel::bounded(1);
        let feed = InputFeed::new(rx, 48_000, 2, input.left, input.right);
        engine.inputs.insert(
            uuid.to_string(),
            LiveInput {
                source_id: 1,
                token,
                rate: 48_000,
                device: input.device,
                left: input.left,
                right: input.right,
            },
        );
        engine
            .core
            .lock()
            .unwrap()
            .sources
            .push(Source::new(uuid.to_string(), Feed::Input(feed)));
    }

    fn has_sound(engine: &AudioEngine, uuid: &str) -> bool {
        engine.core.lock().unwrap().sources.iter().any(|s| s.uuid == uuid)
    }

    /// A microphone whose device was unplugged is dropped with its sound:
    /// kept, it looked connected, silent, and was never subscribed again.
    /// Dropped, it is taken again once the device is back.
    #[test]
    fn a_microphone_whose_device_went_is_dropped_to_be_taken_again() {
        let mut engine = AudioEngine::with_parts(
            Box::new(|_: &str, _: u16, _: Arc<OutputRing>| Err(anyhow::anyhow!("no devices here"))),
            Box::new(OneApp(Arc::new(AtomicBool::new(false)))),
        );
        let uuid = engine.add_input("Lectern", "USB Mixer", 0, 1);
        let mut capture = crate::audio::AudioManager::listing(&["USB Mixer"]);
        let sub = capture.open_for_test(0, "USB Mixer");
        // Subscribed, as `connect_inputs` does with a device there.
        engine.inputs.insert(
            uuid.clone(),
            LiveInput {
                source_id: 0,
                token: sub.token,
                rate: 48_000,
                device: "USB Mixer".into(),
                left: 0,
                right: 1,
            },
        );
        let feed = InputFeed::new(sub.receiver, 48_000, 2, 0, 1);
        engine
            .core
            .lock()
            .unwrap()
            .sources
            .push(Source::new(uuid.clone(), Feed::Input(feed)));
        engine.connect_inputs(&mut capture);
        assert!(has_sound(&engine, &uuid), "running: kept");

        capture.lose_for_test(0);
        assert_eq!(capture.forget_lost(), ["USB Mixer"]);
        engine.connect_inputs(&mut capture);
        assert!(!has_sound(&engine, &uuid), "its sound went with its device");
        assert!(
            !engine.inputs.contains_key(&uuid),
            "to be subscribed again once it is back"
        );
    }

    /// A microphone whose device is not open yet is taken as soon as its
    /// device has opened — on a thread of its own, the show's frames not
    /// waiting — not two seconds on.
    #[test]
    fn a_microphone_is_taken_as_soon_as_its_device_opens() {
        let mut engine = AudioEngine::with_parts(
            Box::new(|_: &str, _: u16, _: Arc<OutputRing>| Err(anyhow::anyhow!("no devices here"))),
            Box::new(OneApp(Arc::new(AtomicBool::new(false)))),
        );
        let uuid = engine.add_input("Lectern", "USB Mixer", 0, 1);
        let mut capture = crate::audio::AudioManager::listing(&["USB Mixer"]);
        capture.open_without_devices_for_test();
        engine.connect_inputs(&mut capture);
        assert!(!has_sound(&engine, &uuid), "its device opening");
        capture.wait_opens_for_test();
        engine.connect_inputs(&mut capture);
        assert!(has_sound(&engine, &uuid), "taken once open");
    }

    /// A microphone's subscription is released, its sound with it, once a
    /// show loaded has its input on other channels, as an app's sound, or not
    /// at all — so that it is subscribed again as what it now is; one still
    /// the same is kept.
    #[test]
    fn a_microphone_is_let_go_with_its_sound_once_its_input_is_something_else() {
        let mut engine = AudioEngine::with_parts(
            Box::new(|_: &str, _: u16, _: Arc<OutputRing>| Err(anyhow::anyhow!("no devices here"))),
            Box::new(OneApp(Arc::new(AtomicBool::new(false)))),
        );
        let kept = engine.add_input("Lectern", "USB Mixer", 0, 1);
        let moved = engine.add_input("Handheld", "USB Mixer", 2, 3);
        let made_app = engine.add_input("Laptop", "USB Mixer", 4, 5);
        let removed = engine.add_input("Spare", "USB Mixer", 6, 7);
        for (token, uuid) in (0..).zip([&kept, &moved, &made_app, &removed]) {
            subscribed(&mut engine, uuid, token);
        }

        let mut show = engine.config().clone();
        let handheld = show.inputs.iter_mut().find(|i| i.uuid == moved).unwrap();
        handheld.left = 8;
        handheld.right = 9;
        let laptop = show.inputs.iter_mut().find(|i| i.uuid == made_app).unwrap();
        laptop.app = Some("us.zoom.xos".into());
        laptop.device = crate::audio::app_sound::device_name("us.zoom.xos");
        show.inputs.retain(|i| i.uuid != removed);
        engine.load(show);

        let mut let_go = Vec::new();
        engine.release_inputs(|_, token| let_go.push(token));
        let_go.sort_unstable();
        assert_eq!(let_go, [1, 2, 3], "each let go");
        assert_eq!(engine.inputs.keys().collect::<Vec<_>>(), [&kept], "the same one kept");
        assert!(has_sound(&engine, &kept), "and its sound");
        for uuid in [&moved, &made_app, &removed] {
            assert!(!has_sound(&engine, uuid), "the sound goes with its subscription");
        }
    }

    /// A microphone made an app's sound and back in two shows loaded in one
    /// frame loses its sound on the second load — and its subscription with
    /// it, so it is subscribed afresh rather than looking connected, silent.
    #[test]
    fn a_microphone_made_an_app_and_back_in_one_frame_is_subscribed_afresh() {
        let mut engine = AudioEngine::with_parts(
            Box::new(|_: &str, _: u16, _: Arc<OutputRing>| Err(anyhow::anyhow!("no devices here"))),
            Box::new(OneApp(Arc::new(AtomicBool::new(false)))),
        );
        let uuid = engine.add_input("Lectern", "USB Mixer", 0, 1);
        subscribed(&mut engine, &uuid, 7);
        let mic = engine.config().clone();
        let mut app = mic.clone();
        let input = app.inputs.iter_mut().find(|i| i.uuid == uuid).unwrap();
        input.app = Some("us.zoom.xos".into());
        input.device = crate::audio::app_sound::device_name("us.zoom.xos");

        engine.load(app);
        engine.load(mic);
        assert!(!has_sound(&engine, &uuid), "the second load drops what is mixed under it");
        let mut let_go = Vec::new();
        engine.release_inputs(|_, token| let_go.push(token));
        assert_eq!(let_go, [7], "the subscription goes with it");
        assert!(!engine.inputs.contains_key(&uuid), "to be made afresh");
    }

    struct FakeDevice(Arc<AtomicBool>);

    impl outputs::Playing for FakeDevice {
        fn failed(&self) -> bool {
            self.0.load(Ordering::Relaxed)
        }
    }

    /// A bus playing on `device`, with `open` opening its devices.
    fn engine_on(device: &str, open: outputs::Opener) -> (AudioEngine, String) {
        let mut engine = AudioEngine::with_opener(open);
        let bus = engine.default_bus().expect("Master").to_string();
        engine
            .edit_bus(&bus, |b| b.device = Some(device.into()))
            .expect("bus");
        (engine, bus)
    }

    fn device_ok(engine: &AudioEngine) -> Option<bool> {
        engine.snapshot().buses[0].device_ok
    }

    /// A bus whose device is missing — a show opened on another Mac, where
    /// finding out takes the OS a third of a second — never holds up a frame,
    /// and the device is still looked for every two seconds.
    #[test]
    fn a_missing_device_never_holds_up_the_frame() {
        let tries = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counted = Arc::clone(&tries);
        let (mut engine, _) = engine_on(
            "NOPE",
            Box::new(move |name, _, _| {
                counted.fetch_add(1, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(400));
                anyhow::bail!("no sound device called '{name}'")
            }),
        );
        let start = Instant::now();
        let mut slowest = Duration::ZERO;
        while start.elapsed() < Duration::from_millis(2600) {
            let frame = Instant::now();
            engine.poll_devices();
            slowest = slowest.max(frame.elapsed());
            std::thread::sleep(Duration::from_millis(16));
        }
        assert!(
            slowest < Duration::from_millis(50),
            "a frame waited {slowest:?}"
        );
        assert!(tries.load(Ordering::Relaxed) >= 2, "looked for again");
        assert_eq!(device_ok(&engine), Some(false));
    }

    /// A live bus's feed made anew under the same bus (its mics changed)
    /// hands the mixer its new channel for the rest of the bus at once.
    #[test]
    fn a_live_feed_made_anew_gets_the_rest_of_the_bus() {
        let mut engine = AudioEngine::with_opener(Box::new(|_, _, _| anyhow::bail!("no devices")));
        let bus = engine.default_bus().expect("Master").to_string();
        engine.outputs.pretend_live(&bus);
        let feed = || {
            let (_tx, frames) = crossbeam_channel::bounded(1);
            LiveBusFeed {
                source_id: 1,
                token: 1,
                frames,
                counts: Arc::default(),
                mics: Vec::new(),
                control: Arc::default(),
                rest: crossbeam_channel::bounded(8),
            }
        };
        // The mixing thread runs meanwhile, sending: the channel itself is
        // compared, not what arrives.
        let sends_to = |engine: &AudioEngine, tx: &crossbeam_channel::Sender<reader::Frame>| {
            let core = engine.core.lock().unwrap();
            let live = core.buses[0].live.as_ref().expect("played live");
            live.tx.same_channel(tx)
        };
        let first = feed();
        let first_rx = first.rest.0.clone();
        engine.live_taps.insert(bus.clone(), first);
        // Taken live: the device thread said so, and the mix applied it.
        engine.apply();
        assert!(sends_to(&engine, &first_rx));
        let again = feed();
        let again_rx = again.rest.0.clone();
        engine.live_taps.insert(bus.clone(), again);
        engine.live_feeds_changed();
        assert!(sends_to(&engine, &again_rx), "the new feed's channel");
    }

    /// Every bus set live gets its mics: the inputs on its own device sent
    /// to it — not another device's, not one sent elsewhere; a bus not set
    /// live, none.
    #[test]
    fn each_live_bus_takes_the_mics_on_its_own_device() {
        let mut engine = AudioEngine::with_opener(Box::new(|_, _, _| anyhow::bail!("no devices")));
        let master = engine.default_bus().expect("Master").to_string();
        let pa = engine.add_bus("PA");
        let wedges = engine.add_bus("Wedges");
        let on = |b: &mut AudioBusConfig| {
            b.device = Some("Scarlett".into());
            b.live = true;
        };
        engine.edit_bus(&pa, on).expect("PA");
        engine.edit_bus(&wedges, on).expect("Wedges");
        engine
            .edit_bus(&master, |b| b.device = Some("Scarlett".into()))
            .expect("Master");
        let lectern = engine.add_input("Lectern", "Scarlett", 0, 0);
        let handheld = engine.add_input("Handheld", "Scarlett", 1, 1);
        let laptop = engine.add_input("Laptop", "USB Audio", 0, 1);
        for (uuid, bus) in [(&lectern, &pa), (&lectern, &wedges), (&handheld, &pa), (&laptop, &pa)] {
            let strip = engine.config.strips.iter_mut().find(|s| s.uuid == *uuid).expect("strip");
            strip.sends.push(bus.clone());
        }
        let mut got: Vec<(String, Vec<String>)> = engine
            .live_direct()
            .into_iter()
            .map(|(bus, mics)| (bus, mics.into_iter().map(|(m, _)| m.uuid).collect()))
            .collect();
        got.sort();
        let mut want = vec![
            (pa.clone(), vec![lectern.clone(), handheld.clone()]),
            (wedges.clone(), vec![lectern.clone()]),
        ];
        want.sort();
        assert_eq!(got, want);
    }

    /// Two live buses on one device play at one buffer, the smallest set:
    /// the device has only one. Another device's keeps its own.
    #[test]
    fn live_buses_on_one_device_share_its_buffer() {
        let bus = |name: &str, device: &str, frames: Option<u32>, live: bool| AudioBusConfig {
            device: Some(device.into()),
            live,
            live_frames: frames,
            ..AudioBusConfig::new(name)
        };
        let mut buses = vec![
            bus("PA", "Scarlett", Some(256), true),
            bus("Wedges", "Scarlett", None, true),
            bus("Lobby", "Octo", Some(128), true),
            bus("Stream", "Scarlett", Some(32), false),
        ];
        // Either way round: the smallest, not the last.
        for _ in 0..2 {
            let shared = live_frames_shared(&buses);
            let of = |name: &str| buses.iter().find(|b| b.name == name).map(|b| shared.get(&b.uuid).copied());
            assert_eq!(of("PA"), Some(Some(64)), "PA at the Wedges' 64");
            assert_eq!(of("Wedges"), Some(Some(64)));
            assert_eq!(of("Lobby"), Some(Some(128)), "another device: its own");
            assert_eq!(of("Stream"), Some(None), "not live");
            buses.swap(0, 1);
        }
    }

    /// A live bus's setting: saved only when set, a buffer kept to those
    /// offered, its state shown.
    #[test]
    fn a_live_bus_is_saved_and_shown_as_set() {
        let plain: AudioBusConfig =
            serde_json::from_value(serde_json::json!({ "uuid": "b", "name": "PA" })).expect("bus");
        assert!(!plain.live && plain.live_frames.is_none(), "an older show: not live");
        let saved = serde_json::to_value(&plain).expect("saved");
        assert!(saved.get("live").is_none() && saved.get("live_frames").is_none(), "{saved}");
        let mut engine = AudioEngine::with_opener(Box::new(|_, _, _| anyhow::bail!("no devices")));
        let pa = engine.add_bus("PA");
        engine
            .edit_bus(&pa, |b| {
                b.device = Some("Scarlett".into());
                b.live = true;
                b.live_frames = Some(100);
            })
            .expect("PA");
        let snap = engine.snapshot();
        let bus = snap.buses.iter().find(|b| b.config.uuid == pa).expect("PA");
        assert!(bus.config.live);
        assert_eq!(bus.config.live_frames, None, "100 is not offered: 64");
        assert_eq!(bus.live, Some(false), "set live, not playing live here");
        assert_eq!(
            bus.device_note.as_deref(),
            Some("Live: waits for a mic on its own device sent to it")
        );
        engine.edit_bus(&pa, |b| b.live_frames = Some(128)).expect("PA");
        let frames = engine.config.buses.iter().find(|b| b.uuid == pa).map(live_frames_of);
        assert_eq!(frames, Some(128));
    }

    /// A live bus's mics: those sent to it, and those whose send is off but
    /// kept — so turning a send off and on is not a new feed (the device
    /// opened again); a mic never sent there is not among them.
    #[test]
    fn a_live_buses_mics_keep_a_send_turned_off() {
        let mut engine = AudioEngine::with_opener(Box::new(|_, _, _| anyhow::bail!("no devices")));
        let pa = engine.add_bus("PA");
        engine.edit_bus(&pa, |b| {
            b.device = Some("Mic".into());
            b.live = true;
        }).expect("bus");
        let a = engine.add_input("Lectern", "Mic", 0, 0);
        let b = engine.add_input("Podium", "Mic", 1, 1);
        let c = engine.add_input("Spare", "Mic", 2, 2);
        for (mic, sent, kept) in [(&a, true, true), (&b, false, true), (&c, false, false)] {
            engine
                .edit_source(mic, |s| {
                    s.sends = if sent { vec![pa.clone()] } else { Vec::new() };
                    s.sent_before = if kept { vec![pa.clone()] } else { Vec::new() };
                    // c's level set while never sent: not among the mics.
                    s.send_settings.insert(pa.clone(), SendConfig { gain_db: -6.0, ..SendConfig::default() });
                })
                .expect("mic");
        }
        let mics = |engine: &AudioEngine| -> Vec<(String, bool)> {
            engine
                .live_direct()
                .into_iter()
                .find(|(bus, _)| *bus == pa)
                .map(|(_, m)| m.into_iter().map(|(i, kept)| (i.uuid, kept)).collect())
                .unwrap_or_default()
        };
        assert_eq!(
            mics(&engine),
            [(a.clone(), false), (b.clone(), true)],
            "sent and kept; never the one never sent"
        );
        // A toggled off, b on: the same mics in the same order — the same feed.
        engine.edit_source(&a, |s| s.sends.clear()).expect("a");
        engine.edit_source(&b, |s| s.sends = vec![pa.clone()]).expect("b");
        assert_eq!(mics(&engine), [(a.clone(), true), (b.clone(), false)], "not reordered");
    }

    /// A live bus's mic plays at its send's level: before the fader on a
    /// monitor mix (the fader left out), after it otherwise.
    /// A bus removing the room's echo gets its microphones cleaned of what
    /// the room plays: sound devices' inputs, not an app's sound or a
    /// camera's. A cleaned microphone keeps what its canceller learnt while
    /// its settings change, and lets it go when the bus goes live or the
    /// room goes.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn a_bus_removing_the_rooms_echo_cleans_only_its_microphones() {
        let mut engine = AudioEngine::with_opener(Box::new(|_, _, _| anyhow::bail!("no devices")));
        // Its blocks mixed here, one by one: not by the mixer's thread.
        engine.stop.store(true, Ordering::Relaxed);
        engine.thread.take().unwrap().join().unwrap();
        let room = engine.add_bus("Room");
        let call = engine.add_bus("CALL");
        let mic = engine.add_input("Lectern", "Mic", 0, 0);
        let camera = engine.add_input_of_deck("Camera", "Capture", (0, 1), "deck1");
        let zoom = engine.add_app_input("Zoom", "us.zoom.xos");
        for uuid in [&mic, &camera, &zoom] {
            let fifo = Arc::new(Mutex::new(std::collections::VecDeque::new()));
            engine.core.lock().unwrap().sources.push(Source::new(uuid.clone(), Feed::Fifo(fifo)));
            engine
                .edit_source(uuid, |s| s.sends = vec![room.clone(), call.clone()])
                .expect("source");
        }
        // A cleaning let go goes once its sends have faded (a block), and
        // the bus's echo removal with them (one more).
        let echo_of = |engine: &AudioEngine, uuid: &str| -> Vec<String> {
            let mut core = engine.core.lock().unwrap();
            core.process_block();
            core.process_block();
            core.source(uuid).unwrap().echo.iter().map(|p| p.room.clone()).collect()
        };
        assert!(echo_of(&engine, &mic).is_empty(), "nothing asked yet");
        engine.edit_bus(&call, |b| b.echo_room = Some(room.clone())).expect("bus");
        assert_eq!(echo_of(&engine, &mic), vec![room.clone()]);
        assert!(echo_of(&engine, &camera).is_empty(), "a camera's sound is played, not cleaned");
        assert!(echo_of(&engine, &zoom).is_empty(), "the call is what is taken out");
        {
            let core = engine.core.lock().unwrap();
            assert!(core.source(&mic).unwrap().mic);
            assert!(!core.source(&camera).unwrap().mic && !core.source(&zoom).unwrap().mic);
            assert_eq!(core.bus(&call).unwrap().echo_room.as_deref(), Some(room.as_str()));
            assert!(core.bus(&room).unwrap().room.is_some(), "the room is heard for");
            assert!(core.bus(&call).unwrap().room.is_none());
        }
        // A fader moved keeps the canceller (and what it learnt).
        for _ in 0..20 {
            engine.core.lock().unwrap().process_block();
        }
        engine.edit_source(&mic, |s| s.gain_db = -3.0).expect("mic");
        assert!(
            engine.core.lock().unwrap().source(&mic).unwrap().echo[0].heard_blocks() >= 20,
            "kept"
        );
        // Sent to the call no more, and back: the same canceller all along,
        // knowing the room when the send comes on again.
        let heard = |engine: &AudioEngine| engine.core.lock().unwrap().source(&mic).unwrap().echo[0].heard_blocks();
        engine.edit_source(&mic, |s| s.sends = vec![room.clone()]).expect("mic");
        assert_eq!(echo_of(&engine, &mic), vec![room.clone()]);
        let before = heard(&engine);
        engine.edit_source(&mic, |s| s.sends = vec![room.clone(), call.clone()]).expect("mic");
        assert_eq!(echo_of(&engine, &mic), vec![room.clone()]);
        assert!(heard(&engine) > before, "the same one");
        // Not a microphone any more (its input made a camera's sound): let go.
        engine.config.inputs.iter_mut().find(|i| i.uuid == mic).unwrap().deck = Some("deck2".into());
        engine.apply();
        {
            let core = engine.core.lock().unwrap();
            let echo = &core.source(&mic).unwrap().echo;
            assert!(echo.len() == 1 && !echo[0].wanted, "kept to cross back, not asked for");
        }
        assert!(echo_of(&engine, &mic).is_empty());
        engine.config.inputs.iter_mut().find(|i| i.uuid == mic).unwrap().deck = None;
        engine.apply();
        assert_eq!(echo_of(&engine, &mic), vec![room.clone()]);
        // A live bus mixes its mics in its device: none cleaned there.
        engine.edit_bus(&call, |b| b.live = true).expect("bus");
        assert!(echo_of(&engine, &mic).is_empty());
        assert!(engine.core.lock().unwrap().bus(&room).unwrap().room.is_none());
        engine.edit_bus(&call, |b| b.live = false).expect("bus");
        assert_eq!(echo_of(&engine, &mic), vec![room.clone()]);
        // Another room: this one fades out first, then that one comes in.
        let stage = engine.add_bus("Stage");
        engine.edit_bus(&call, |b| b.echo_room = Some(stage.clone())).expect("bus");
        {
            let core = engine.core.lock().unwrap();
            let bus = core.bus(&call).unwrap();
            assert_eq!(bus.echo_room.as_deref(), Some(room.as_str()), "the old room fading out");
            assert!(!bus.echo_on);
            assert_eq!(bus.echo_next.as_deref(), Some(stage.as_str()));
        }
        assert_eq!(echo_of(&engine, &mic), vec![stage.clone()]);
        assert_eq!(engine.core.lock().unwrap().bus(&call).unwrap().echo_room.as_deref(), Some(stage.as_str()));
        engine.edit_bus(&call, |b| b.echo_room = Some(room.clone())).expect("bus");
        assert_eq!(echo_of(&engine, &mic), vec![room.clone()]);
        // The room gone: so is the echo removal.
        engine.remove_bus(&room).expect("room");
        assert!(echo_of(&engine, &mic).is_empty());
        assert_eq!(engine.config().buses.iter().find(|b| b.uuid == call).unwrap().echo_room, None);
    }

    /// A microphone's cleaning, new, starts from where its strip's
    /// processing is: a leveler that has turned a quiet voice up keeps it
    /// up on the call's bus.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn a_new_cleaning_starts_from_its_strips_settled_leveler() {
        let mut engine = AudioEngine::with_opener(Box::new(|_, _, _| anyhow::bail!("no devices")));
        engine.stop.store(true, Ordering::Relaxed);
        engine.thread.take().unwrap().join().unwrap();
        let room = engine.add_bus("Room");
        let call = engine.add_bus("CALL");
        let mic = engine.add_input("Lectern", "Mic", 0, 0);
        let fifo = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        engine.core.lock().unwrap().sources.push(Source::new(mic.clone(), Feed::Fifo(fifo.clone())));
        engine
            .edit_source(&mic, |s| {
                s.sends = vec![room.clone(), call.clone()];
                s.leveler = LevelerConfig {
                    enabled: true,
                    speed_secs: 0.5,
                    ..LevelerConfig::default()
                };
            })
            .expect("mic");
        // A quiet voice for 3 s: the leveler turns it up.
        for b in 0..300 {
            #[allow(clippy::cast_precision_loss)]
            fifo.lock().unwrap().extend((0..BLOCK_FRAMES).map(|i| {
                let v = 0.02 * ((b * BLOCK_FRAMES + i) as f32 * 0.05).sin();
                [v, v]
            }));
            engine.core.lock().unwrap().process_block();
        }
        let settled = engine.core.lock().unwrap().source(&mic).unwrap().dynamics.snapshot().leveler_gain_db;
        assert!(settled > 3.0, "the leveler rose: {settled}");
        engine.edit_bus(&call, |b| b.echo_room = Some(room.clone())).expect("bus");
        {
            let core = engine.core.lock().unwrap();
            let path = &core.source(&mic).unwrap().echo[0];
            assert!((path.chain.snapshot().leveler_gain_db - settled).abs() < 1e-3, "starts where the strip is");
        }
        // A show loaded starts the strip afresh, and its cleaning with it.
        engine.load(engine.config().clone());
        let core = engine.core.lock().unwrap();
        let source = core.source(&mic).unwrap();
        assert_eq!(source.echo.len(), 1, "the canceller kept");
        assert!(
            (source.echo[0].chain.snapshot().leveler_gain_db - source.dynamics.snapshot().leveler_gain_db).abs() < 1e-3,
            "afresh too"
        );
        assert!(source.dynamics.snapshot().leveler_gain_db.abs() < 1e-3);
    }

    #[test]
    fn a_live_mics_gain_is_its_sends() {
        let mut engine = AudioEngine::with_opener(Box::new(|_, _, _| anyhow::bail!("no devices")));
        let wedge = engine.add_bus("Wedge");
        let mic = engine.add_input("Lectern", "Mic", 0, 0);
        let gain = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let (_tx, frames) = crossbeam_channel::bounded(1);
        engine.live_taps.insert(
            wedge.clone(),
            LiveBusFeed {
                source_id: 1,
                token: 1,
                frames,
                counts: Arc::default(),
                mics: vec![(mic.clone(), (0, 0), Arc::clone(&gain))],
                control: Arc::default(),
                rest: crossbeam_channel::bounded(1),
            },
        );
        {
            let fifo = Arc::new(Mutex::new(std::collections::VecDeque::new()));
            engine.core.lock().unwrap().sources.push(Source::new(mic.clone(), Feed::Fifo(fifo)));
        }
        engine.edit_bus(&wedge, |b| b.pre_fader = true).expect("bus");
        engine
            .edit_source(&mic, |s| {
                s.gain_db = -20.0;
                s.muted = false;
                s.sends = vec![wedge.clone()];
                s.send_settings.insert(wedge.clone(), SendConfig { gain_db: -6.0, ..SendConfig::default() });
            })
            .expect("mic");
        let heard = || f32::from_bits(gain.load(Ordering::Relaxed));
        assert!((heard() - db_to_gain(-6.0)).abs() < 1e-6, "before the fader: {}", heard());
        engine.edit_bus(&wedge, |b| b.pre_fader = false).expect("bus");
        assert!((heard() - db_to_gain(-26.0)).abs() < 1e-6, "after it: {}", heard());
        engine
            .edit_source(&mic, |s| s.send_settings.get_mut(&wedge).unwrap().mode = SendMode::Pre)
            .expect("mic");
        assert!((heard() - db_to_gain(-6.0)).abs() < 1e-6, "the send's own say: {}", heard());
    }

    /// Shows saved before sends had levels load as they sounded: every send
    /// at unity, after the fader; a level out of range comes back at unity,
    /// its point kept; a bus removed takes its send settings with it.
    #[test]
    fn send_settings_load_and_go_with_their_bus() {
        let old: AudioStripConfig =
            serde_json::from_value(serde_json::json!({ "uuid": "mic", "sends": ["m"] })).expect("strip");
        assert!(old.send_settings.is_empty());
        let bus: AudioBusConfig =
            serde_json::from_value(serde_json::json!({ "uuid": "m", "name": "Master" })).expect("bus");
        assert!(!bus.pre_fader);
        assert_eq!(old.send_to(&bus), core::Send { bus: "m".into(), gain: 1.0, pre: false });
        let wild: AudioStripConfig = serde_json::from_value(serde_json::json!({
            "uuid": "mic",
            "send_settings": { "m": { "gain_db": 99.0, "mode": "pre" } }
        }))
        .expect("strip");
        assert_eq!(wild.send_settings["m"], SendConfig { gain_db: 0.0, mode: SendMode::Pre });

        let mut engine = AudioEngine::with_opener(Box::new(|_, _, _| anyhow::bail!("no devices")));
        let wedge = engine.add_bus("Wedge");
        let mic = engine.add_input("Lectern", "Mic", 0, 0);
        engine.config.strips.iter_mut().find(|s| s.uuid == mic).unwrap().send_settings.insert(
            wedge.clone(),
            SendConfig { gain_db: -3.0, mode: SendMode::Post },
        );
        engine.remove_bus(&wedge).expect("removed");
        assert!(engine.config.strips.iter().all(|s| s.send_settings.is_empty()));
    }

    /// The mixer's own leveler gain for each live mic's strip reaches its
    /// bus's callback, for when it opens again.
    #[test]
    fn a_live_mics_leveler_is_tracked_from_the_mixers() {
        let mut engine = AudioEngine::with_opener(Box::new(|_, _, _| anyhow::bail!("no devices")));
        let control = Arc::new(live::LiveControl::default());
        let (_tx, frames) = crossbeam_channel::bounded(1);
        engine.live_taps.insert(
            "bus".into(),
            LiveBusFeed {
                source_id: 1,
                token: 1,
                frames,
                counts: Arc::default(),
                mics: vec![
                    ("mic".into(), (0, 0), Arc::default()),
                    ("gone".into(), (1, 1), Arc::default()),
                ],
                control: Arc::clone(&control),
                rest: crossbeam_channel::bounded(1),
            },
        );
        {
            let mut core = engine.core.lock().unwrap();
            let fifo = Arc::new(Mutex::new(std::collections::VecDeque::new()));
            let mut mic = Source::new("mic", Feed::Fifo(fifo));
            mic.dynamics.configure(&dynamics::SourceSettings {
                leveler: LevelerConfig::speech(),
                ..Default::default()
            });
            mic.dynamics.start_leveler_at(4.5);
            core.sources.push(mic);
        }
        engine.track_live_levelers();
        assert!((control.leveler(0) - 4.5).abs() < 1e-6);
        assert!(control.leveler(1).is_nan(), "no such strip: none");
    }

    /// The effect a bus has, asked for again, is kept as it is — its saved
    /// settings and bypass; another one starts afresh.
    #[test]
    fn the_same_effect_asked_for_again_keeps_its_settings() {
        let mut engine = AudioEngine::with_opener(Box::new(|_, _, _| anyhow::bail!("no devices")));
        let bus = engine.default_bus().expect("Master").to_string();
        engine.set_insert(&bus, Some("aufx:lpas:appl".into())).expect("set");
        engine
            .edit_bus(&bus, |b| {
                let insert = b.insert.as_mut().expect("insert");
                insert.settings = Some(Arc::from("c2F2ZWQ="));
                insert.bypass = true;
            })
            .expect("bus");
        engine.set_insert(&bus, Some("aufx:lpas:appl".into())).expect("again");
        let insert = engine.config.buses[0].insert.clone().expect("insert");
        assert_eq!(insert.settings.as_deref(), Some("c2F2ZWQ="));
        assert!(insert.bypass);
        engine.set_insert(&bus, Some("aufx:hpas:appl".into())).expect("another");
        let insert = engine.config.buses[0].insert.clone().expect("insert");
        assert!(insert.settings.is_none() && !insert.bypass, "another starts afresh");
        assert!(engine.set_insert("nosuchbus", None).is_err());
    }

    /// A bus takes one of Apple's effects as its insert: it loads (out of
    /// Nida) and plays. One not installed here fails and says why — the bus
    /// heard without it; taken out, no insert.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_bus_takes_an_audio_unit_insert() {
        let mut engine = AudioEngine::with_opener(Box::new(|_, _, _| anyhow::bail!("no devices")));
        let bus = engine.default_bus().expect("Master").to_string();
        let set = |engine: &mut AudioEngine, component: Option<&str>| {
            engine
                .edit_bus(&bus, |b| {
                    b.insert = component.map(|c| AudioInsertConfig {
                        component: c.into(),
                        name: c.into(),
                        bypass: false,
                        settings: None,
                    });
                })
                .expect("bus");
        };
        let state_becomes = |engine: &AudioEngine, want: &str| {
            let end = Instant::now() + Duration::from_secs(10);
            loop {
                let status = engine.snapshot().buses[0].insert_status.clone();
                if status.as_ref().is_some_and(|s| s.state == want) || Instant::now() > end {
                    return status;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        set(&mut engine, Some("aufx:lpas:appl"));
        let playing = state_becomes(&engine, "playing").expect("a status");
        assert_eq!(playing.state, "playing", "{playing:?}");
        engine
            .edit_bus(&bus, |b| b.insert.as_mut().expect("insert").bypass = true)
            .expect("bus");
        assert_eq!(
            engine.snapshot().buses[0].insert_status.as_ref().map(|s| s.state.as_str()),
            Some("bypassed"),
            "the running insert bypassed"
        );
        assert!(engine.open_insert_window(&bus).is_ok(), "its window asked for");
        assert!(engine.open_insert_window("nosuchbus").is_err_and(|e| e.starts_with("no audio bus")));
        assert!((playing.latency_ms - 20.0).abs() < 0.5, "the handoff's 20 ms and none of its own: {}", playing.latency_ms);
        set(&mut engine, Some("aufx:none:none"));
        let failed = state_becomes(&engine, "failed").expect("a status");
        assert!(failed.why.as_deref().is_some_and(|w| w.contains("not installed on this Mac")), "{:?}", failed.why);
        assert!(engine.open_insert_window(&bus).is_err_and(|e| e.contains("not loaded")), "failed: none");
        assert_eq!(failed.state, "failed");
        assert!(failed.why.is_some(), "says why");
        set(&mut engine, None);
        assert!(engine.snapshot().buses[0].insert_status.is_none());
        assert!(engine.open_insert_window(&bus).is_err_and(|e| e.contains("has no effect")));
        // A bus removed with an effect on it: its window goes too.
        let gone = engine.add_bus("Gone");
        engine
            .edit_bus(&gone, |b| {
                b.insert = Some(AudioInsertConfig {
                    component: "aufx:lpas:appl".into(),
                    name: "AULowpass".into(),
                    bypass: false,
                    settings: None,
                });
            })
            .expect("bus");
        au_editor::CLOSED.lock().unwrap().retain(|k| *k != gone);
        engine.remove_bus(&gone).expect("removed");
        assert!(au_editor::CLOSED.lock().unwrap().contains(&gone), "its window closed");
        // A show loaded with the same effect makes it afresh (what it held
        // was the old show's); one whose bus has none loses it.
        set(&mut engine, Some("aufx:lpas:appl"));
        let running = |engine: &AudioEngine| {
            engine.core.lock().unwrap().buses[0].insert.as_ref().map(|i| Arc::clone(&i.status))
        };
        let before = running(&engine).expect("an insert");
        engine.load(engine.config.clone());
        let after = running(&engine).expect("an insert");
        assert!(!Arc::ptr_eq(&before, &after), "made afresh");
        let mut show = engine.config.clone();
        show.buses[0].insert = None;
        engine.load(show);
        assert!(running(&engine).is_none(), "the old show's insert is gone");
    }

    /// A playing insert's own settings reach the show's bus within a few
    /// seconds, as the plug-in's saved state, for the show to save.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_bus_inserts_settings_are_kept_for_the_show() {
        use base64::Engine as _;
        let mut engine = AudioEngine::with_opener(Box::new(|_, _, _| anyhow::bail!("no devices")));
        let bus = engine.default_bus().expect("Master").to_string();
        engine
            .edit_bus(&bus, |b| {
                b.insert = Some(AudioInsertConfig {
                    component: "aufx:lpas:appl".into(),
                    name: "AULowpass".into(),
                    bypass: false,
                    settings: None,
                });
            })
            .expect("bus");
        let end = Instant::now() + Duration::from_secs(10);
        let settings = loop {
            engine.poll_devices();
            let settings = engine.config.buses[0].insert.as_ref().and_then(|i| i.settings.clone());
            if settings.is_some() || Instant::now() > end {
                break settings;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let settings = settings.expect("its settings kept");
        let bytes = base64::engine::general_purpose::STANDARD.decode(settings.as_bytes()).expect("base64");
        assert!(bytes.starts_with(b"bplist"), "a binary property list");
    }

    /// A show loaded tells each live bus's callback to start its
    /// processing afresh, as the mixer's own is.
    #[test]
    fn a_show_loaded_starts_live_buses_afresh() {
        let mut engine = AudioEngine::with_opener(Box::new(|_, _, _| anyhow::bail!("no devices")));
        let control = Arc::new(live::LiveControl::default());
        let (_tx, frames) = crossbeam_channel::bounded(1);
        engine.live_taps.insert(
            "bus".into(),
            LiveBusFeed {
                source_id: 1,
                token: 1,
                frames,
                counts: Arc::default(),
                mics: Vec::new(),
                control: Arc::clone(&control),
                rest: crossbeam_channel::bounded(1),
            },
        );
        let before = control.afreshes();
        engine.load(engine.config.clone());
        assert_eq!(control.afreshes(), before + 1);
    }

    /// A strip saved before the de-esser loads with it off; one saved with
    /// it out of range loads with it off too.
    #[test]
    fn an_older_strip_loads_with_its_de_esser_off() {
        let old: AudioStripConfig =
            serde_json::from_value(serde_json::json!({ "uuid": "mic" })).expect("strip");
        assert_eq!(old.de_esser, DeEsserConfig::default());
        let wild: AudioStripConfig = serde_json::from_value(serde_json::json!({
            "uuid": "mic",
            "de_esser": { "enabled": true, "hz": 99_000.0 }
        }))
        .expect("strip");
        assert_eq!(wild.de_esser, DeEsserConfig::default(), "out of range: off");
        let kept: AudioStripConfig = serde_json::from_value(serde_json::json!({
            "uuid": "mic",
            "de_esser": { "enabled": true, "hz": 5_000.0, "threshold_db": -20.0 }
        }))
        .expect("strip");
        assert!(kept.de_esser.enabled && (kept.de_esser.hz - 5_000.0).abs() < 1e-3);
    }

    /// A strip saved before the EQ loads with it off and flat; one saved with
    /// a band out of range loses that band alone.
    #[test]
    fn an_older_strip_loads_with_its_eq_off() {
        let old: AudioStripConfig =
            serde_json::from_value(serde_json::json!({ "uuid": "mic" })).expect("strip");
        assert_eq!(old.eq, EqConfig::default());
        let wild: AudioStripConfig = serde_json::from_value(serde_json::json!({
            "uuid": "mic",
            "eq": { "enabled": true, "bands": [
                { "hz": 150.0, "gain_db": -3.0 },
                { "hz": 350.0, "gain_db": 99.0 },
                { "hz": 3000.0 },
                { "hz": 8000.0 }
            ] }
        }))
        .expect("strip");
        assert!(wild.eq.enabled);
        assert!((wild.eq.bands[0].gain_db + 3.0).abs() < 1e-6, "kept");
        assert!(wild.eq.bands[1].gain_db.abs() < 1e-6, "out of range: as new");
    }

    /// A strip saved before the gate loads with it off; one saved with a gate
    /// out of range, off too.
    #[test]
    fn an_older_strip_loads_with_its_gate_off() {
        let old: AudioStripConfig =
            serde_json::from_value(serde_json::json!({ "uuid": "mic" })).expect("strip");
        assert_eq!(old.gate, GateConfig::default());
        assert!(!old.gate.enabled);
        let wild: AudioStripConfig = serde_json::from_value(serde_json::json!({
            "uuid": "mic", "gate": { "enabled": true, "range_db": 90.0 }
        }))
        .expect("strip");
        assert_eq!(wild.gate, GateConfig::default(), "out of range: off");
        let set: AudioStripConfig = serde_json::from_value(serde_json::json!({
            "uuid": "mic", "gate": { "enabled": true, "threshold_db": -45.0 }
        }))
        .expect("strip");
        assert!(set.gate.enabled && (set.gate.threshold_db + 45.0).abs() < 1e-6);
    }

    /// A live bus's callback gets each mic's strip processing and balance
    /// in its feed's order, and the bus's own compressor, limiter and delay.
    #[test]
    fn a_live_bus_takes_its_strips_and_its_own_settings() {
        let mut config = AudioMixConfig::default();
        let mut bus = AudioBusConfig::new("PA");
        bus.delay_ms = 12.0;
        bus.limiter.ceiling_db = -3.0;
        bus.compressor.enabled = true;
        let strip = |uuid: &str, hz: f32, balance: f32| {
            let mut s: AudioStripConfig =
                serde_json::from_value(serde_json::json!({ "uuid": uuid })).expect("strip");
            s.low_cut.enabled = true;
            s.low_cut.hz = hz;
            s.balance = balance;
            s.delay_ms = 40.0;
            s
        };
        config.strips = vec![strip("a", 80.0, -0.5), strip("b", 150.0, 0.25)];
        let uuid = bus.uuid.clone();
        config.buses.push(bus);
        let got = live_settings(&config, &uuid, ["b", "a"].into_iter()).expect("the bus");
        assert_eq!(got.delay_ms, 12.0);
        assert_eq!(got.limiter.ceiling_db, -3.0);
        assert!(got.compressor.enabled);
        assert_eq!((got.mics[0].low_cut.hz, got.mics[0].balance), (150.0, 0.25), "feed order");
        assert_eq!((got.mics[1].low_cut.hz, got.mics[1].balance), (80.0, -0.5));
        assert_eq!(got.mics[2], live::LiveMicSettings::default(), "no third mic");
        assert!(live_settings(&config, "gone", std::iter::empty()).is_none());
    }

    /// A device found plays its bus; one that fails (unplugged) is let go
    /// and looked for again.
    #[test]
    fn a_device_plays_its_bus_and_is_found_again_when_it_fails() {
        let failed = Arc::new(AtomicBool::new(false));
        let tries = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let (flag, counted) = (Arc::clone(&failed), Arc::clone(&tries));
        let (mut engine, bus) = engine_on(
            "Speakers",
            Box::new(move |_, _, _| {
                counted.fetch_add(1, Ordering::Relaxed);
                flag.store(false, Ordering::Relaxed);
                Ok(Box::new(FakeDevice(Arc::clone(&flag))))
            }),
        );
        let until = |engine: &mut AudioEngine, want: Option<bool>| {
            let end = Instant::now() + Duration::from_secs(4);
            while device_ok(engine) != want && Instant::now() < end {
                engine.poll_devices();
                std::thread::sleep(Duration::from_millis(10));
            }
            device_ok(engine)
        };
        assert_eq!(until(&mut engine, Some(true)), Some(true), "playing");
        let playing_into_ring = engine
            .core
            .lock()
            .unwrap()
            .bus(&bus)
            .is_some_and(|b| !b.outputs.is_empty());
        assert!(playing_into_ring, "the bus plays into the device's ring");
        failed.store(true, Ordering::Relaxed);
        assert_eq!(until(&mut engine, Some(false)), Some(false), "let go");
        assert_eq!(until(&mut engine, Some(true)), Some(true), "found again");
        assert!(tries.load(Ordering::Relaxed) >= 2);
    }

    /// A meter moving is sound: a source playing above the floor, heard or
    /// not, or a bus heard above it; quieter, or nothing at all, is not.
    #[test]
    fn sound_is_a_meter_above_the_floor() {
        let engine = AudioEngine::new();
        assert!(!engine.sounding(-60.0), "nothing at all");
        engine.core.lock().unwrap().sources.push(Source::new(
            "mic00001",
            Feed::Fifo(Arc::new(Mutex::new(std::collections::VecDeque::new()))),
        ));
        let set_source = |level: f32| {
            engine.core.lock().unwrap().sources[0].set_signal_for_tests([level, 0.0]);
        };
        set_source(0.0005); // about −66 dBFS
        assert!(!engine.sounding(-60.0), "below the floor");
        set_source(0.01); // −40 dBFS
        assert!(engine.sounding(-60.0), "a source playing");
        set_source(0.0);
        let bus = engine.core.lock().unwrap().buses.first().map(|b| b.uuid.clone());
        assert!(bus.is_some(), "a show starts with Master");
        engine.core.lock().unwrap().buses[0].set_meter_for_tests([0.0, 0.02]);
        assert!(engine.sounding(-60.0), "a bus heard");
    }

    fn with_clip(uuid: &str) -> AudioEngine {
        let mut engine = AudioEngine::new();
        engine.sync_clips(vec![ClipSource {
            deck_uuid: uuid.into(),
            name: "intro.mp4".into(),
            shared: Arc::new(ClipAudioShared::default()),
        }]);
        engine
    }

    fn at(level: f32) -> HashMap<String, f32> {
        std::iter::once(("d1".to_string(), level)).collect()
    }

    fn strip(engine: &AudioEngine) -> AudioStripConfig {
        engine
            .config()
            .strips
            .iter()
            .find(|s| s.uuid == "d1")
            .cloned()
            .expect("the clip's strip")
    }

    fn gate(engine: &AudioEngine) -> f32 {
        engine
            .snapshot()
            .sources
            .iter()
            .find(|s| s.uuid == "d1")
            .expect("the clip")
            .gate
    }

    /// The loudest sample a bus plays over `secs`.
    fn loudest(engine: &AudioEngine, bus: &str, secs: f64) -> f32 {
        let tap = engine.tap(bus).expect("the bus");
        let end = Instant::now() + Duration::from_secs_f64(secs);
        let mut peak = 0.0_f32;
        while Instant::now() < end {
            while let Ok(chunk) = tap.receiver.try_recv() {
                peak = chunk.samples.iter().fold(peak, |p, s| p.max(s.abs()));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        engine.untap(tap.token);
        peak
    }

    #[test]
    fn an_ndi_sources_sound_is_a_strip_heard_as_it_goes_on_air() {
        let mut engine = AudioEngine::new();
        let master = engine.default_bus().expect("Master").to_string();
        let (tx, rx) = crossbeam_channel::unbounded();
        let sound = |feed| LiveSound {
            uuid: "d1".into(),
            decks: vec!["d1".into()],
            name: "STUDIO (Camera 1)".into(),
            key: 7,
            feed,
            was: None,
        };
        engine.sync_live(vec![sound(Some(LiveFeed {
            rx,
            rate: 44_100,
            channels: 2,
        }))]);
        assert_eq!(engine.live_key("d1"), Some(7));
        assert!(strip(&engine).auto, "Audio Auto, like a clip");
        assert!(strip(&engine).muted, "off until it goes on air");
        let shown = engine.snapshot();
        let source = shown.sources.iter().find(|s| s.uuid == "d1").unwrap();
        assert_eq!(source.name, "STUDIO (Camera 1)");
        assert!(matches!(&source.kind, AudioSourceKind::Live { deck_uuid, .. } if deck_uuid == "d1"));
        assert_eq!(
            engine.auto_sources(),
            vec![("d1".to_string(), "d1".to_string(), None)]
        );

        // A steady level at the sender's own rate, a frame's worth (33 ms)
        // at a time, as NDI sends it.
        let sending = Arc::new(AtomicBool::new(true));
        let sender = {
            let sending = sending.clone();
            std::thread::spawn(move || {
                let frame = vec![0.5_f32; 2 * 1470];
                while sending.load(Ordering::Relaxed) {
                    let _ = tx.send(crate::audio::PcmChunk {
                        samples: frame.clone(),
                        lost_before: 0,
                    });
                    std::thread::sleep(Duration::from_micros(33_333));
                }
            })
        };
        engine.set_on_air(HashMap::new());
        let off = loudest(&engine, &master, 0.3);
        engine.set_on_air(at(1.0));
        let on = loudest(&engine, &master, 0.5);
        sending.store(false, Ordering::Relaxed);
        let _ = sender.join();
        assert!(off < 1e-4, "silent off air: peak {off}");
        assert!(on > 0.3, "heard on air: peak {on}");

        // The same key again changes nothing; gone, the strip is kept.
        engine.sync_live(vec![sound(None)]);
        assert_eq!(engine.live_key("d1"), Some(7));
        engine.sync_live(Vec::new());
        assert_eq!(engine.live_key("d1"), None);
        assert!(engine.snapshot().sources.iter().all(|s| s.uuid != "d1"));
        assert!(engine.config().strips.iter().any(|s| s.uuid == "d1"));
    }

    /// A live source's sound for `sync_live`, with no feed: its strip, and
    /// the layers showing it.
    fn live(uuid: &str, decks: &[&str]) -> LiveSound {
        LiveSound {
            uuid: uuid.into(),
            decks: decks.iter().map(|d| (*d).to_string()).collect(),
            name: "MEETING (Active Speaker)".into(),
            key: 7,
            feed: None,
            was: None,
        }
    }

    fn strip_of(engine: &AudioEngine, uuid: &str) -> Option<AudioStripConfig> {
        engine.config().strips.iter().find(|s| s.uuid == uuid).cloned()
    }

    /// A source's strip is found by the source — the same in every run and
    /// show — under a name no path or URL trips over, whatever the source
    /// is called.
    #[test]
    fn a_live_sources_strip_is_named_for_the_source() {
        let speaker = live_strip_uuid("ndi:MEETING (MS Teams - Džiuginta Ž.)");
        assert!(speaker.starts_with("live-"), "{speaker}");
        assert_eq!(speaker.len(), 21);
        assert!(speaker[5..].bytes().all(|b| b.is_ascii_hexdigit()), "{speaker}");
        assert_eq!(speaker, live_strip_uuid("ndi:MEETING (MS Teams - Džiuginta Ž.)"));
        assert_ne!(speaker, live_strip_uuid("ndi:MEETING (MS Teams - Active Speaker)"));
        assert_ne!(live_strip_uuid("ndi:a"), live_strip_uuid("stream:a"));
        // As written into shows: it may never change.
        assert_eq!(live_strip_uuid("ndi:STUDIO (Camera 1)"), "live-eef4bf17dced22a9");
    }

    /// A show can have new live sound start off, without Audio Auto — a
    /// call's sound is in the show another way, and each participant's over
    /// NDI beside it would be an echo. It is the show's, saved with it; the
    /// strips there already keep what they were set to.
    #[test]
    fn new_live_sound_starts_off_in_a_show_set_so() {
        let mut engine = AudioEngine::new();
        let master = engine.default_bus().expect("Master").to_string();
        assert!(!engine.live_starts_off(), "as a clip's, unless set");
        engine.sync_live(vec![live("before", &["d1"])]);
        engine.set_live_starts_off(true);
        assert!(engine.snapshot().live_starts_off);
        engine.sync_live(vec![live("before", &["d1"]), live("joined", &["d2"])]);
        let joined = strip_of(&engine, "joined").expect("its strip");
        assert!(!joined.auto, "no Audio Auto");
        assert!(joined.muted, "off, the operator's to switch on");
        assert_eq!(joined.sends, vec![master], "pressed On, it is heard on the first bus");
        assert!(strip_of(&engine, "before").unwrap().auto, "one there already keeps its setting");
        // On air, it stays off: nothing presses its button.
        engine.set_on_air([("joined".to_string(), 1.0)].into_iter().collect());
        assert!(strip_of(&engine, "joined").unwrap().muted);

        // Saved with the show, and left out of one not set so.
        let saved = serde_json::to_string(engine.config()).unwrap();
        assert!(saved.contains("\"live_starts_off\":true"), "{saved}");
        let loaded: AudioMixConfig = serde_json::from_str(&saved).unwrap();
        assert!(loaded.live_starts_off);
        engine.set_live_starts_off(false);
        let saved = serde_json::to_string(engine.config()).unwrap();
        assert!(!saved.contains("live_starts_off"), "{saved}");
        let older: AudioMixConfig = serde_json::from_str(&saved).unwrap();
        assert!(!older.live_starts_off, "a show from before: with Audio Auto");
        engine.sync_live(vec![
            live("before", &["d1"]),
            live("joined", &["d2"]),
            live("later", &["d3"]),
        ]);
        assert!(strip_of(&engine, "later").unwrap().auto, "back to Audio Auto for new ones");
    }

    /// A source is one strip, the source's own, whichever layers show it:
    /// they are told with it — the first as the one it is shown with — and
    /// may come and go, the strip staying as it was set; the source gone
    /// and shown again, its strip is there as set.
    #[test]
    fn a_source_is_one_strip_whichever_layers_show_it() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["d1"])]);
        engine.sync_live(vec![live("live-x", &["d1", "d2", "d3"])]);
        for layer in ["d1", "d2", "d3"] {
            assert!(strip_of(&engine, layer).is_none(), "no strip of a layer's own: {layer}");
        }
        assert_eq!(
            engine.live_decks(),
            vec![(
                "live-x".to_string(),
                vec!["d1".to_string(), "d2".to_string(), "d3".to_string()]
            )]
        );
        let shown = engine.snapshot();
        let lives: Vec<_> = shown
            .sources
            .iter()
            .filter(|s| matches!(s.kind, AudioSourceKind::Live { .. }))
            .collect();
        assert_eq!(lives.len(), 1, "one strip");
        assert_eq!(lives[0].uuid, "live-x");
        assert!(matches!(
            &lives[0].kind,
            AudioSourceKind::Live { deck_uuid, also } if deck_uuid == "d1" && also == &["d2", "d3"]
        ));
        assert_eq!(
            engine.auto_sources(),
            vec![("live-x".to_string(), "d1".to_string(), None)]
        );

        // The first layer removed: the same strip, as set, the next its first.
        engine
            .edit_source("live-x", |s| {
                s.gain_db = -6.0;
                s.auto = false;
            })
            .unwrap();
        engine.set_solo("live-x", true).unwrap();
        engine.sync_live(vec![live("live-x", &["d2", "d3"])]);
        let shown = engine.snapshot();
        let strip = shown.sources.iter().find(|s| s.uuid == "live-x").expect("still there");
        assert!((strip.gain_db + 6.0).abs() < 1e-6 && !strip.auto && strip.solo, "as set");
        assert!(matches!(&strip.kind, AudioSourceKind::Live { deck_uuid, .. } if deck_uuid == "d2"));
        assert_eq!(engine.config().strips.len(), 1, "nothing copied");

        // Every layer gone, and the source shown again by a new one.
        engine.sync_live(Vec::new());
        assert!(engine.snapshot().sources.is_empty());
        engine.sync_live(vec![live("live-x", &["d9"])]);
        let again = strip_of(&engine, "live-x").expect("found again");
        assert!((again.gain_db + 6.0).abs() < 1e-6 && !again.auto, "as it was set");
        assert_eq!(engine.config().strips.len(), 1);
    }

    /// A source added to a show is never heard the moment it is added: its
    /// own strip is found again with its level, sends and Audio Auto as
    /// they were set, and Off — however it was left when the source was
    /// last there. Its very layers back (an undo), it is as it was. And the
    /// show's own sources, as its scene was loaded, are heard as the show
    /// has them from their first sound.
    #[test]
    fn a_source_added_again_starts_off_whatever_strip_it_finds() {
        let left_on = |engine: &mut AudioEngine| {
            engine
                .edit_source("live-x", |s| {
                    s.auto = false;
                    s.muted = false;
                    s.gain_db = -6.0;
                })
                .unwrap();
        };
        let on = |engine: &AudioEngine| !strip_of(engine, "live-x").expect("its strip").muted;
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["d1"])]);
        left_on(&mut engine);
        // Its only input removed — and put back by an undo: as it was.
        engine.sync_live(Vec::new());
        engine.sync_live(vec![live("live-x", &["d1"])]);
        assert!(on(&engine), "the same layer back: On as it was");
        // Removed, and the source added anew: Off, its level as set.
        engine.sync_live(Vec::new());
        engine.sync_live(vec![live("live-x", &["d2"])]);
        assert!(!on(&engine), "added again: Off");
        assert!((strip_of(&engine, "live-x").unwrap().gain_db + 6.0).abs() < 1e-6, "its level kept");
        // That add undone, and the removal before it: its first layer is
        // back, and it is On as it was with that layer.
        engine.sync_live(Vec::new());
        engine.sync_live(vec![live("live-x", &["d1"])]);
        assert!(on(&engine), "its first layer back: On, as it was with it");
        // And done again (redo): Off, as it was with the other.
        engine.sync_live(Vec::new());
        engine.sync_live(vec![live("live-x", &["d2"])]);
        assert!(!on(&engine), "the other layer back: Off, as it was with it");
        // With Audio Auto it comes on as it goes on air, as ever.
        engine.edit_source("live-x", |s| s.auto = true).unwrap();
        engine.sync_live(Vec::new());
        engine.sync_live(vec![live("live-x", &["d3"])]);
        assert!(!on(&engine));
        engine.set_on_air([("live-x".to_string(), 1.0)].into_iter().collect());
        assert!(on(&engine), "on air: switched on");

        // A show opened with the strip saved On: its own source, shown by
        // the layer the show has it on, is heard as saved from its first
        // sound. One the scene has not, added later, starts Off.
        let mut show = AudioEngine::new();
        show.sync_live(vec![live("live-x", &["d1"]), live("live-late", &["d2"])]);
        for uuid in ["live-x", "live-late"] {
            show.edit_source(uuid, |s| {
                s.auto = false;
                s.muted = false;
            })
            .unwrap();
        }
        let saved = show.config().clone();
        let mut engine = AudioEngine::new();
        engine.load(saved.clone());
        engine.sync_live(vec![live("live-x", &["d1"])]);
        assert!(on(&engine), "the show's own: On, as saved");
        engine.sync_live(vec![live("live-x", &["d1"]), live("live-late", &["d8"])]);
        assert!(strip_of(&engine, "live-late").unwrap().muted, "not in the show's scene: Off");
        engine.sync_live(Vec::new());
        engine.sync_live(vec![live("live-x", &["d5"])]);
        assert!(!on(&engine), "the show's own too, once gone and added anew");

        // One of the show's whose input is removed before it was ever
        // heard: added anew, by another layer, it is new — Off. The add
        // undone and the removal undone, its own layer back, it is the
        // show's: On, as saved.
        let mut engine = AudioEngine::new();
        engine.load(saved);
        engine.sync_live(vec![live("live-x", &["d6"])]);
        assert!(!on(&engine), "by another layer: new");
        engine.sync_live(Vec::new());
        engine.sync_live(vec![live("live-x", &["d1"]), live("live-late", &["d2"])]);
        assert!(on(&engine), "its own layer back: the show's, On as saved");
        assert!(!strip_of(&engine, "live-late").unwrap().muted, "there all along: On, as saved");
    }

    /// A layer that showed a source more than once: it is the last time
    /// that counts. On with it alone; then Off while another showed the
    /// source and it joined that one; back alone, the source is Off.
    #[test]
    fn a_sources_on_goes_by_the_last_time_its_layer_showed_it() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["d1"])]);
        engine
            .edit_source("live-x", |s| {
                s.auto = false;
                s.muted = false;
            })
            .unwrap();
        engine.sync_live(Vec::new());
        engine.sync_live(vec![live("live-x", &["d3"])]);
        assert!(strip_of(&engine, "live-x").unwrap().muted, "added anew: Off");
        engine.sync_live(vec![live("live-x", &["d3", "d1"])]);
        assert!(strip_of(&engine, "live-x").unwrap().muted, "joined by the first: as it is");
        engine.sync_live(Vec::new());
        engine.sync_live(vec![live("live-x", &["d1"])]);
        assert!(strip_of(&engine, "live-x").unwrap().muted, "Off, as when it last showed it");
    }

    /// An input replaced by another showing the same source in one breath —
    /// a remove and an add before the mixer looks again, another show
    /// opened that has the source on another input: it is a new input, and
    /// the strip is not as the other left it. Off, not soloed, and seen by
    /// Audio Auto for the first time. Back the same way, it is as it was.
    #[test]
    fn an_input_replaced_in_one_breath_is_a_new_one() {
        let mut engine = AudioEngine::new();
        let soloed = |engine: &AudioEngine| {
            engine.snapshot().sources.iter().any(|s| s.uuid == "live-x" && s.solo)
        };
        engine.sync_live(vec![live("live-x", &["d1"])]);
        engine
            .edit_source("live-x", |s| {
                s.auto = false;
                s.muted = false;
            })
            .unwrap();
        engine.set_solo("live-x", true).unwrap();
        engine.sync_live(vec![live("live-x", &["d2"])]);
        assert!(strip_of(&engine, "live-x").unwrap().muted, "another input: Off");
        assert!(!soloed(&engine), "nor soloed");
        engine.sync_live(vec![live("live-x", &["d1"])]);
        assert!(!strip_of(&engine, "live-x").unwrap().muted, "the first back: On, as it was");
        assert!(soloed(&engine), "and soloed, as it was");
        // Joined by another, and the first then removed: the same source
        // going on, nothing changes.
        engine.sync_live(vec![live("live-x", &["d1", "d3"])]);
        engine.sync_live(vec![live("live-x", &["d3"])]);
        assert!(!strip_of(&engine, "live-x").unwrap().muted && soloed(&engine), "going on");
        // Switched Off since — and then, in one breath, the first is back
        // and the other gone (two steps undone at once): it is as it was
        // when the first stopped showing it, though another went on.
        engine.edit_source("live-x", |s| s.muted = true).unwrap();
        engine.set_solo("live-x", false).unwrap();
        engine.sync_live(vec![live("live-x", &["d1"])]);
        assert!(!strip_of(&engine, "live-x").unwrap().muted, "On, as when the first left");
        assert!(soloed(&engine), "and soloed, as then");

        // Another show opened, which has the source on another input, its
        // strip saved On with Audio Auto, the source off air there — and
        // off air it was here: Audio Auto sees that input for the first
        // time and switches it Off. (What it saw of the other show's input
        // — off air too — would have left it On.) The reverse: saved Off,
        // on air there as it was here — switched On.
        for on_air in [false, true] {
            let level = || -> HashMap<String, f32> {
                [("live-x".to_string(), if on_air { 1.0 } else { 0.0 })].into_iter().collect()
            };
            let mut engine = AudioEngine::new();
            engine.sync_live(vec![live("live-x", &["a1"])]);
            engine.set_on_air(level());
            engine.set_solo("live-x", true).unwrap();
            assert_eq!(strip_of(&engine, "live-x").unwrap().muted, !on_air, "by Audio Auto");
            let mut other = engine.config().clone();
            let theirs = other.strips.iter_mut().find(|s| s.uuid == "live-x").unwrap();
            theirs.muted = on_air;
            theirs.layers = vec!["b1".to_string()];
            engine.load(other);
            engine.sync_live(vec![live("live-x", &["b1"])]);
            // (Not On for the moment before Audio Auto has seen it, saved
            // On though it be: its sound is running already.)
            assert!(strip_of(&engine, "live-x").unwrap().muted, "till Audio Auto has seen that input");
            assert!(!engine.snapshot().sources.iter().any(|s| s.solo), "the other show's solo is gone");
            engine.set_on_air(level());
            assert_eq!(strip_of(&engine, "live-x").unwrap().muted, !on_air, "seen for the first time");
        }
    }

    /// A show opened whose settings have a strip of a running source's name
    /// — of an input that show had once and removed: the running source is
    /// not switched on by it for the moment till the show's scene, which
    /// has no such input, is in place. The same for a copy of the running
    /// show brought back.
    #[test]
    fn a_show_opened_does_not_switch_a_running_source_before_its_scene_is_there() {
        for brought_back in [false, true] {
            a_strip_of_its_name_does_not_switch_a_running_source(brought_back);
        }
    }

    fn a_strip_of_its_name_does_not_switch_a_running_source(brought_back: bool) {
        let mut engine = AudioEngine::new();
        let master = engine.default_bus().expect("Master").to_string();
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut running = live("live-x", &["d1"]);
        running.feed = Some(LiveFeed {
            rx,
            rate: 44_100,
            channels: 2,
        });
        engine.sync_live(vec![running]);
        engine.edit_source("live-x", |s| s.auto = false).unwrap();
        assert!(strip_of(&engine, "live-x").unwrap().muted, "Off here");
        let sending = Arc::new(AtomicBool::new(true));
        let sender = {
            let sending = sending.clone();
            std::thread::spawn(move || {
                let frame = vec![0.5_f32; 2 * 1470];
                while sending.load(Ordering::Relaxed) {
                    let _ = tx.send(crate::audio::PcmChunk {
                        samples: frame.clone(),
                        lost_before: 0,
                    });
                    std::thread::sleep(Duration::from_micros(33_333));
                }
            })
        };
        let mut other = engine.config().clone();
        let stale = other.strips.iter_mut().find(|s| s.uuid == "live-x").unwrap();
        stale.muted = false;
        stale.layers = vec!["an input that show had once".to_string()];
        if brought_back {
            engine.reload(other);
        } else {
            engine.load(other);
        }
        let before_its_scene = loudest(&engine, &master, 0.4);
        // That show's scene has no input of it.
        engine.sync_live(Vec::new());
        let after = loudest(&engine, &master, 0.3);
        sending.store(false, Ordering::Relaxed);
        let _ = sender.join();
        assert!(
            before_its_scene < 1e-4,
            "not switched on by a strip of its name (brought back: {brought_back}): peak {before_its_scene}"
        );
        assert!(after < 1e-4, "and gone with the scene: peak {after}");
    }

    /// A show's settings loaded with a strip of a running source's name
    /// that belongs to OTHER layers — that show's own input of the source,
    /// or one it had once: it is not the running input's, and stays in the
    /// settings as the file has it. The running input goes on exactly as
    /// it is heard — On or Off, at its level, sent where it was, soloed or
    /// not — till the mixer has looked: then, shown by that show's input,
    /// the source is as the show has it; the scene before staying (an
    /// incomplete copy), the strip it had is its strip. The strip of the
    /// very layer running is that input's: as it says, at once — a copy
    /// of the show, with or without its scene.
    #[test]
    fn a_strip_of_other_layers_is_not_a_running_sources_own() {
        // (With a feed, so that the mixing thread has the source: what it
        // is heard by is read there.)
        let running = |on: bool| {
            let mut engine = AudioEngine::new();
            let (tx, rx) = crossbeam_channel::unbounded();
            let mut sound = live("live-x", &["d1"]);
            sound.feed = Some(LiveFeed {
                rx,
                rate: 48_000,
                channels: 2,
            });
            engine.sync_live(vec![sound]);
            engine
                .edit_source("live-x", |s| {
                    s.auto = false;
                    s.muted = !on;
                    s.gain_db = -2.0;
                })
                .unwrap();
            (engine, tx)
        };
        // Heard: (On, its level, each send's bus, level and point).
        let heard = |engine: &AudioEngine| {
            let core = engine.core.lock().unwrap();
            let source = core.sources.iter().find(|s| s.uuid == "live-x").expect("its sound");
            let sent: Vec<(String, f32, bool)> =
                source.sends.iter().map(|send| (send.bus.clone(), send.gain, send.pre)).collect();
            (!source.muted, source.gain_db, sent)
        };
        // That show: the source on an input of its own, at another level
        // and sent nowhere — and (`its_buses`) its first bus taking its
        // sends before the fader, where this one takes them after.
        let theirs = |engine: &AudioEngine, on: bool, its_buses: bool| {
            let mut other = engine.config().clone();
            let strip = other.strips.iter_mut().find(|s| s.uuid == "live-x").unwrap();
            strip.muted = !on;
            strip.gain_db = -11.0;
            strip.sends.clear();
            strip.layers = vec!["that show's input".to_string()];
            if its_buses {
                other.buses[0].pre_fader = !other.buses[0].pre_fader;
            }
            other
        };
        for (on_here, on_there) in [(false, true), (true, true), (true, false), (false, false)] {
            let what = format!("On here: {on_here}, On there: {on_there}");
            // The show's scene comes: its input shows the source.
            let (mut engine, _tx) = running(on_here);
            engine.set_solo("live-x", true).unwrap();
            let before = heard(&engine);
            assert!(before.2.iter().any(|(_, _, pre)| !pre), "sent to the first bus, after its fader");
            let other = theirs(&engine, on_there, true);
            engine.load(other);
            assert_eq!(
                heard(&engine),
                before,
                "{what}: at the load, exactly as it is heard — its sends at the points they had"
            );
            assert!(engine.solos.contains("live-x"), "{what}: soloed still");
            let the_shows = strip_of(&engine, "live-x").unwrap();
            assert_eq!(!the_shows.muted, on_there, "{what}: the show's strip as its file has it");
            assert!((the_shows.gain_db + 11.0).abs() < 1e-6 && the_shows.sends.is_empty());
            // (A command for it now waits for the look.)
            engine.note_inputs_now(&[("live-x".to_string(), vec!["d1".to_string()])]);
            assert!(
                matches!(engine.edit_source("live-x", |s| s.muted = false), Err(AudioMixError::InputsChanged(_))),
                "{what}: which strip is its own, the look says"
            );
            engine.sync_live(vec![live("live-x", &["that show's input"])]);
            let now = heard(&engine);
            assert_eq!(now.0, on_there, "{what}: shown by the show's input, as the show has it");
            assert!((now.1 + 11.0).abs() < 1e-6 && now.2.is_empty(), "{what}: its level and sends");
            assert!(!engine.solos.contains("live-x"), "{what}: the show's input is not soloed");
            // The show's input removed and the input of the show before
            // back under its id (a preset): new to this show — Off, not as
            // this show's strip was while it left.
            engine.sync_live(vec![live("live-x", &["d1"])]);
            assert!(!heard(&engine).0, "{what}: an input of the show before is new here: Off");

            // The scene before stays (an incomplete copy): the strip it had.
            let (mut engine, _tx) = running(on_here);
            let before = heard(&engine);
            let other = theirs(&engine, on_there, false);
            engine.load(other);
            engine.sync_live(vec![live("live-x", &["d1"])]);
            assert_eq!(heard(&engine), before, "{what}: the scene staying, as it was");
            let its_own = strip_of(&engine, "live-x").unwrap();
            assert_eq!(!its_own.muted, on_here, "{what}: the strip it had is its strip");
            assert_eq!(its_own.layers, vec!["d1".to_string()]);
            assert_eq!(engine.config().strips.iter().filter(|s| s.uuid == "live-x").count(), 1);
            engine.edit_source("live-x", |s| s.gain_db = -3.0).expect("and takes commands again");

            // Two shows opened one after the other before the mixer looks,
            // each with the source on an input of its own: heard as it was
            // before the first.
            let (mut engine, _tx) = running(on_here);
            let before = heard(&engine);
            let other = theirs(&engine, on_there, true);
            engine.load(other.clone());
            engine.load(other);
            assert_eq!(heard(&engine), before, "{what}: through two loads");
        }

        // The strip of the very layer running: that input's, at once.
        let (mut engine, _tx) = running(false);
        let mut same = engine.config().clone();
        same.strips.iter_mut().find(|s| s.uuid == "live-x").unwrap().muted = false;
        engine.load(same);
        assert!(heard(&engine).0, "the same input: as it says, at once");
        assert!(!strip_of(&engine, "live-x").unwrap().muted);
        engine.sync_live(vec![live("live-x", &["d1"])]);
        assert!(heard(&engine).0, "and after the look at the scene");

        // Another input's strip, with Audio Auto, while this input is on
        // Main: it goes on as it is heard, its scene staying — On, or, one
        // switched Off by hand on Main, Off: Audio Auto, which has seen it
        // on Main all along, does not switch it On as if it had just come.
        for by_hand_off in [false, true] {
            let mut engine = AudioEngine::new();
            let on_main = || -> HashMap<String, f32> { [("live-x".to_string(), 1.0)].into_iter().collect() };
            engine.sync_live(vec![live("live-x", &["d1"])]);
            engine.set_on_air(on_main());
            assert!(!strip_of(&engine, "live-x").unwrap().muted, "on Main: On");
            let mut other = engine.config().clone();
            other.strips.iter_mut().find(|s| s.uuid == "live-x").unwrap().layers =
                vec!["that show's input".to_string()];
            if by_hand_off {
                engine.edit_source("live-x", |s| s.muted = true).unwrap();
            }
            engine.load(other);
            engine.sync_live(vec![live("live-x", &["d1"])]);
            engine.set_on_air(on_main());
            assert_eq!(strip_of(&engine, "live-x").unwrap().muted, by_hand_off, "with the scene staying");
        }

        // An older Nida's show loaded while the source runs on a layer that
        // show has no strip for, the show having it on a layer of its own:
        // what the show says of its own layer is the source's strip at
        // the look-over.
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["running"])]);
        engine
            .edit_source("live-x", |s| {
                s.auto = false;
                s.muted = false;
                s.gain_db = -2.0;
            })
            .unwrap();
        let mut legacy = engine.config().clone();
        legacy.live_by_source = false;
        let mut of_its_layer = strip_of(&engine, "live-x").unwrap();
        of_its_layer.uuid = "its own".into();
        of_its_layer.layers.clear();
        of_its_layer.gain_db = -9.0;
        of_its_layer.muted = true;
        legacy.strips.retain(|s| s.uuid != "live-x");
        legacy.strips.push(of_its_layer);
        engine.load(legacy);
        assert!(strip_of(&engine, "live-x").is_none(), "nothing said of the running input: heard as it is");
        engine.adopt_layer_strips(&[("live-x".to_string(), vec!["its own".to_string()], false)]);
        engine.sync_live(vec![live("live-x", &["its own"])]);
        let theirs = strip_of(&engine, "live-x").unwrap();
        assert!((theirs.gain_db + 9.0).abs() < 1e-6 && theirs.muted, "as the show has its layer");
        assert_eq!(engine.config().strips.iter().filter(|s| s.uuid == "live-x").count(), 1);

        // One on Main with Audio Auto, switched Off by hand: Off still. What
        // Audio Auto has seen of it stays; it is not taken for newly on air.
        let mut engine = AudioEngine::new();
        let on_air = || -> HashMap<String, f32> { [("live-x".to_string(), 1.0)].into_iter().collect() };
        engine.sync_live(vec![live("live-x", &["d1"])]);
        engine.set_on_air(on_air());
        assert!(!strip_of(&engine, "live-x").unwrap().muted, "on Main: On");
        engine.edit_source("live-x", |s| s.muted = true).unwrap();
        engine.load(engine.config().clone());
        engine.sync_live(vec![live("live-x", &["d1"])]);
        engine.set_on_air(on_air());
        assert!(strip_of(&engine, "live-x").unwrap().muted, "Off by hand on Main: not switched On again");
    }

    /// A show opened that says NOTHING of a running source, its first bus
    /// taking sends before the fader where the running show takes them
    /// after: the source, pulled down on its fader and with a gate in,
    /// goes on exactly as the mixing thread has it till the mixer has
    /// looked — its send at the point it had (not made anew against the
    /// bus just loaded, which would pass it by the fader), its gate in.
    /// The same where the show has the source's strip for another input.
    #[test]
    fn a_running_source_the_show_has_no_strip_for_is_left_as_it_is_heard() {
        for the_show_has_another_inputs in [false, true] {
            let mut engine = AudioEngine::new();
            let (_tx, rx) = crossbeam_channel::unbounded();
            let mut sound = live("live-x", &["d1"]);
            sound.feed = Some(LiveFeed {
                rx,
                rate: 48_000,
                channels: 2,
            });
            engine.sync_live(vec![sound]);
            engine
                .edit_source("live-x", |s| {
                    s.auto = false;
                    s.muted = false;
                    s.gain_db = -30.0;
                    s.gate.enabled = true;
                })
                .unwrap();
            let heard = |engine: &AudioEngine| {
                let core = engine.core.lock().unwrap();
                let source = core.sources.iter().find(|s| s.uuid == "live-x").expect("its sound");
                let sent: Vec<(String, f32, bool)> =
                    source.sends.iter().map(|send| (send.bus.clone(), send.gain, send.pre)).collect();
                (!source.muted, source.gain_db, sent, source.dynamics.settings().gate.enabled)
            };
            let before = heard(&engine);
            assert!(before.0 && before.3 && before.2.iter().any(|(_, _, pre)| !pre), "On, gated, after the fader");
            let mut opened = engine.config().clone();
            opened.buses[0].pre_fader = true;
            if the_show_has_another_inputs {
                let theirs = opened.strips.iter_mut().find(|s| s.uuid == "live-x").unwrap();
                theirs.layers = vec!["that show's input".to_string()];
                theirs.gate.enabled = false;
            } else {
                opened.strips.clear();
            }
            engine.load(opened);
            assert_eq!(
                heard(&engine),
                before,
                "at the load, exactly as it was (the show has another input's strip: {the_show_has_another_inputs})"
            );
            // The scene staying, the mixer's look. The show has another
            // input's strip: the one it had is its own still, against the
            // buses the show brought. The show says nothing: new live
            // sound to it — a new strip, off till Audio Auto has seen it.
            engine.sync_live(vec![live("live-x", &["d1"])]);
            let after = heard(&engine);
            if the_show_has_another_inputs {
                assert!(after.0 && (after.1 + 30.0).abs() < 1e-6 && after.3, "its own strip still");
            } else {
                assert!(!after.0 && after.1.abs() < 1e-6 && !after.3, "new to the show: {after:?}");
            }
            assert!(after.2.iter().all(|(_, _, pre)| *pre), "as the show's bus takes its sends now");
        }
    }

    /// The inputs that have gone when the mixer first looks after a load
    /// were the show before's: what the source's strip is then — the show's
    /// — is not remembered for them. Back under its id in this show (a
    /// preset), such an input is new: Off. So with an older Nida's show,
    /// whose strip the look-over installs before that look, and with a
    /// show that has one of two running inputs.
    #[test]
    fn an_input_of_the_show_before_is_not_remembered_by_the_show_opened() {
        let layers = |of: &[&str]| of.iter().map(|l| (*l).to_string()).collect::<Vec<_>>();
        // An older Nida's show: the source on b, its layer's strip On.
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["a"])]);
        engine.edit_source("live-x", |s| s.auto = false).unwrap();
        assert!(strip_of(&engine, "live-x").unwrap().muted, "Off on a");
        let mut legacy = engine.config().clone();
        legacy.live_by_source = false;
        let mut of_b = strip_of(&engine, "live-x").unwrap();
        of_b.uuid = "b".into();
        of_b.layers.clear();
        of_b.muted = false;
        legacy.strips.retain(|s| s.uuid != "live-x");
        legacy.strips.push(of_b);
        engine.load(legacy);
        assert!(engine.adopt_layer_strips(&[("live-x".to_string(), layers(&["b"]), false)]).is_empty());
        engine.sync_live(vec![live("live-x", &["b"])]);
        assert!(!strip_of(&engine, "live-x").unwrap().muted, "On, as the show has its own input");
        engine.sync_live(vec![live("live-x", &["a"])]);
        assert!(strip_of(&engine, "live-x").unwrap().muted, "a, back in this show: new — Off");

        // A show with the source on a alone, On there; here it runs on a
        // and c, Off.
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["a", "c"])]);
        engine.edit_source("live-x", |s| s.auto = false).unwrap();
        let mut other = engine.config().clone();
        let theirs = other.strips.iter_mut().find(|s| s.uuid == "live-x").unwrap();
        theirs.muted = false;
        theirs.layers = layers(&["a"]);
        engine.load(other);
        engine.sync_live(vec![live("live-x", &["a"])]);
        assert!(!strip_of(&engine, "live-x").unwrap().muted, "On, as the show has a");
        engine.sync_live(vec![live("live-x", &["c"])]);
        assert!(strip_of(&engine, "live-x").unwrap().muted, "c, back in this show: new — Off");

        // Within a show, as ever: an input that goes is remembered.
        engine.edit_source("live-x", |s| s.muted = false).unwrap();
        engine.sync_live(vec![live("live-x", &["d"])]);
        engine.sync_live(vec![live("live-x", &["c"])]);
        assert!(!strip_of(&engine, "live-x").unwrap().muted, "c back: On, as when it left");
    }

    /// The look after a load is the first look, an unchanged scene too: from
    /// then on an input that goes is remembered as it was. The show loaded
    /// over itself with the source On; switched Off by hand after; its
    /// input removed and brought back (an undo): Off, as when it left —
    /// not On as the show was loaded.
    #[test]
    fn after_the_first_look_since_a_load_an_input_that_goes_is_remembered() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["a"])]);
        engine
            .edit_source("live-x", |s| {
                s.auto = false;
                s.muted = false;
            })
            .unwrap();
        engine.load(engine.config().clone());
        engine.sync_live(vec![live("live-x", &["a"])]);
        engine.edit_source("live-x", |s| s.muted = true).unwrap();
        engine.sync_live(Vec::new());
        engine.sync_live(vec![live("live-x", &["a"])]);
        assert!(strip_of(&engine, "live-x").unwrap().muted, "Off, as when it was removed");
    }

    /// What is left as heard at a load is left whole: an older Nida's show
    /// with a stream's two layers at unity, one On by hand and one Off,
    /// loaded while the stream is On here at −30 dB and half way through
    /// an Audio Auto fade — heard as it is, at −30 dB and at that fade,
    /// through the load and through the look-over (which says Off, and
    /// tells), till the mixer looks. A capture card whose strip the show
    /// says nothing of: its send at the point it had. And a second show
    /// opened in the same batch that has this very input's strip, Off: Off
    /// at once, with its buses — not held On by the first.
    #[test]
    fn what_is_left_as_heard_at_a_load_is_left_whole() {
        let with_feed = |uuid: &str, decks: &[&str]| {
            let (tx, rx) = crossbeam_channel::unbounded::<crate::audio::PcmChunk>();
            let mut sound = live(uuid, decks);
            sound.feed = Some(LiveFeed {
                rx,
                rate: 48_000,
                channels: 2,
            });
            (sound, tx)
        };
        // Heard: (On, its level, its fade, each send's bus, level and point).
        let heard = |engine: &AudioEngine, uuid: &str| {
            let core = engine.core.lock().unwrap();
            let source = core.sources.iter().find(|s| s.uuid == uuid).expect("its sound");
            let sent: Vec<(String, f32, bool)> =
                source.sends.iter().map(|send| (send.bus.clone(), send.gain, send.pre)).collect();
            (!source.muted, source.gain_db, source.gate, sent)
        };

        // The stream, mid-fade, and the older show's two strips — by hand,
        // and with Audio Auto on both, one switched Off by hand there.
        for their_auto in [false, true] {
            let mut engine = AudioEngine::new();
            let (sound, _tx) = with_feed("live-s", &["a", "b"]);
            engine.sync_live(vec![sound]);
            let at = |level: f32| -> HashMap<String, f32> { [("live-s".to_string(), level)].into_iter().collect() };
            engine.set_on_air(at(1.0));
            engine.edit_source("live-s", |s| s.gain_db = -30.0).unwrap();
            engine.set_on_air(at(0.25));
            let before = heard(&engine, "live-s");
            assert!(before.0 && (before.2 - 0.25).abs() < 1e-6, "On, a quarter of the way down: {before:?}");
            let mut legacy = engine.config().clone();
            legacy.live_by_source = false;
            for (layer, on) in [("a", true), ("b", false)] {
                let mut strip = strip_of(&engine, "live-s").unwrap();
                strip.uuid = layer.into();
                strip.layers.clear();
                strip.auto = their_auto;
                strip.gain_db = 0.0;
                strip.muted = !on;
                legacy.strips.push(strip);
            }
            engine.load(legacy);
            assert_eq!(
                heard(&engine, "live-s"),
                before,
                "at the load: as it is heard, at −30 dB (Audio Auto there: {their_auto})"
            );
            let both = [("live-s".to_string(), vec!["a".to_string(), "b".to_string()], true)];
            let told = engine.adopt_layer_strips(&both);
            assert_eq!(told.is_empty(), their_auto, "by hand, one On and one Off: told");
            assert_eq!(heard(&engine, "live-s"), before, "through the look-over: its fade where it was");
            engine.sync_live(vec![live("live-s", &["a", "b"])]);
            if !their_auto {
                assert!(!heard(&engine, "live-s").0, "the mixer's look: Off, as the look-over said");
            }
            assert!(heard(&engine, "live-s").1.abs() < 1e-6, "and at the show's level from the look on");
        }

        // A capture card the show says nothing of, its bus taking sends
        // before the fader there.
        let mut engine = AudioEngine::new();
        let (sound, _tx) = with_feed("cam-layer", &["cam-layer"]);
        engine.sync_live(vec![sound]);
        engine
            .edit_source("cam-layer", |s| {
                s.auto = false;
                s.muted = false;
                s.gain_db = -30.0;
            })
            .unwrap();
        let before = heard(&engine, "cam-layer");
        assert!(before.3.iter().any(|(_, _, pre)| !pre), "sent after its fader");
        let mut opened = engine.config().clone();
        opened.strips.clear();
        opened.buses[0].pre_fader = true;
        engine.load(opened);
        assert_eq!(heard(&engine, "cam-layer"), before, "the card: its send at the point it had");

        // The show's settings loaded twice in one batch, neither saying
        // anything of the source: the first without a bus for its send,
        // the second with it. The strip carried is the one it had — sent
        // there still — not what the first left of it.
        let mut engine = AudioEngine::new();
        let (sound, _tx) = with_feed("live-x", &["a"]);
        engine.sync_live(vec![sound]);
        let sent = strip_of(&engine, "live-x").unwrap().sends;
        assert!(!sent.is_empty(), "sent to the first bus");
        let mut without = engine.config().clone();
        without.strips.clear();
        let with_its_bus = without.clone();
        without.buses.retain(|bus| !sent.contains(&bus.uuid));
        engine.reload(without);
        assert!(strip_of(&engine, "live-x").unwrap().sends.is_empty(), "no bus for it in the first");
        engine.reload(with_its_bus);
        assert_eq!(strip_of(&engine, "live-x").unwrap().sends, sent, "the second: sent as it was");
        engine.sync_live(vec![live("live-x", &["a"])]);
        assert_eq!(strip_of(&engine, "live-x").unwrap().sends, sent, "and after the look");

        // Two shows opened in one batch: the first has the source's strip
        // for another input, the second for this very one — Off.
        let mut engine = AudioEngine::new();
        let (sound, _tx) = with_feed("live-x", &["a"]);
        engine.sync_live(vec![sound]);
        engine
            .edit_source("live-x", |s| {
                s.auto = false;
                s.muted = false;
            })
            .unwrap();
        let mut first = engine.config().clone();
        first.strips.iter_mut().find(|s| s.uuid == "live-x").unwrap().layers = vec!["another".to_string()];
        let mut second = engine.config().clone();
        second.strips.iter_mut().find(|s| s.uuid == "live-x").unwrap().muted = true;
        engine.load(first);
        assert!(heard(&engine, "live-x").0, "the first: left as heard");
        engine.load(second);
        assert!(!heard(&engine, "live-x").0, "the second has this input's strip: Off at once");
    }

    /// A bus removed while a source is heard by the strip it had at a load
    /// (the settings loaded have its strip for another input): that strip,
    /// which the look puts back if the scene stays, loses its send to the
    /// bus too — it is not saved, nor put back, sent to a bus that is gone.
    #[test]
    fn a_bus_removed_is_gone_from_a_strip_held_over_a_load() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["d1"])]);
        let master = engine.default_bus().expect("Master").to_string();
        assert!(strip_of(&engine, "live-x").unwrap().sends.contains(&master));
        let mut other = engine.config().clone();
        let theirs = other.strips.iter_mut().find(|s| s.uuid == "live-x").unwrap();
        theirs.layers = vec!["that show's input".to_string()];
        engine.load(other);
        engine.remove_bus(&master).expect("removed");
        let staying = [("live-x".to_string(), vec!["d1".to_string()], false)];
        let saved = engine.config_for_saving(&staying, &[]);
        let of_it = saved.strips.iter().find(|s| s.uuid == "live-x").expect("the strip it had");
        assert!(!of_it.sends.contains(&master), "saved without the bus that is gone");
        engine.sync_live(vec![live("live-x", &["d1"])]);
        assert!(!strip_of(&engine, "live-x").unwrap().sends.contains(&master), "and put back without it");
    }

    /// A strip the show has for a source the mixer does not have — its
    /// last input was removed, the mixer has looked — and the source added
    /// again in the same batch as a command for the strip: its inputs are
    /// none the mixer has seen. To be sent again, as for any strip whose
    /// inputs have just changed — and as for a source just added that has
    /// not sounded yet; one the scene does not show is no source.
    #[test]
    fn a_strip_of_a_source_just_added_again_is_to_be_asked_again() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["a"])]);
        engine.sync_live(Vec::new());
        assert!(strip_of(&engine, "live-x").is_some(), "its strip stays with the show");
        assert!(
            matches!(engine.edit_source("live-x", |s| s.muted = false), Err(AudioMixError::NoSuchSource(_))),
            "no input of it, and no command has looked: no such source"
        );
        engine.note_inputs_now(&[
            ("live-x".to_string(), vec!["b".to_string()]),
            ("live-new".to_string(), vec!["n".to_string()]),
        ]);
        for by in ["live-x", "b"] {
            assert!(
                matches!(engine.edit_source(by, |s| s.muted = false), Err(AudioMixError::InputsChanged(_))),
                "added again, by {by}: to be sent again"
            );
            assert!(matches!(engine.set_solo(by, true), Err(AudioMixError::InputsChanged(_))), "solo, by {by}");
        }
        assert!(
            matches!(engine.edit_source("live-new", |s| s.muted = false), Err(AudioMixError::InputsChanged(_))),
            "a source just added that has not sounded: the same answer"
        );
        assert!(
            matches!(engine.edit_source("live-nowhere", |s| s.muted = false), Err(AudioMixError::NoSuchSource(_))),
            "a source the scene does not show: no such source"
        );
        engine.note_inputs_now(&[("live-x".to_string(), Vec::new())]);
        assert!(
            matches!(engine.edit_source("live-x", |s| s.muted = false), Err(AudioMixError::NoSuchSource(_))),
            "named with no input showing it: no such source — not one to be asked again"
        );
        assert!(strip_of(&engine, "live-x").unwrap().muted, "nothing taken");
    }

    /// A source's sound taken from another of its connections carries on:
    /// the source on the mixing thread is the same one — what it holds,
    /// its processing — fed from the other from there on. In another
    /// format it is picked up afresh, as ever.
    #[test]
    fn a_sources_sound_from_another_connection_carries_on() {
        let chunk = |value: f32| crate::audio::PcmChunk {
            samples: vec![value; 4],
            lost_before: 0,
        };
        let from = |key: u64, rate: u32| {
            let (tx, rx) = crossbeam_channel::unbounded::<crate::audio::PcmChunk>();
            let mut sound = live("live-x", &["a", "b"]);
            sound.key = key;
            sound.feed = Some(LiveFeed { rx, rate, channels: 2 });
            (sound, tx)
        };
        // (Another source, and a capture card, beside it: theirs are theirs.)
        let beside = |uuid: &str, key: u64| {
            let (tx, rx) = crossbeam_channel::unbounded::<crate::audio::PcmChunk>();
            let mut sound = live(uuid, &[uuid]);
            sound.key = key;
            sound.feed = Some(LiveFeed {
                rx,
                rate: 48_000,
                channels: 2,
            });
            (sound, tx)
        };
        let still = |uuid: &str, key: u64| {
            let mut sound = live(uuid, &[uuid]);
            sound.key = key;
            sound
        };
        let mut engine = AudioEngine::new();
        let (other, of_other) = beside("live-a", 3);
        let (card, of_card) = beside("card", 5);
        let (first, of_first) = from(7, 48_000);
        engine.sync_live(vec![other, card, first]);
        // Something of its own on the mixing thread, to know it by.
        engine.core.lock().unwrap().sources.iter_mut().for_each(|s| s.held_peak = [0.25; 2]);
        assert!(of_first.send(chunk(0.5)).is_ok());

        let (second, of_second) = from(9, 48_000);
        engine.sync_live(vec![still("live-a", 3), still("card", 5), second]);
        assert_eq!(engine.live_key("live-x"), Some(9), "from the other connection");
        assert!(of_other.send(chunk(0.5)).is_ok(), "the other source's connection is its own still");
        // A capture card's sound picked up anew under its input — the card
        // opened again — is made new, as ever.
        let (card_again, of_card_again) = beside("card", 6);
        let mut x_as_it_is = live("live-x", &["a", "b"]);
        x_as_it_is.key = 9;
        engine.sync_live(vec![still("live-a", 3), card_again, x_as_it_is]);
        {
            let core = engine.core.lock().unwrap();
            let of_the_card = core.sources.iter().find(|s| s.uuid == "card").expect("the card's sound");
            assert!(of_the_card.held_peak[0].abs() < 1e-6, "a card's: a new one");
        }
        assert!(of_card.send(chunk(0.5)).is_err() && of_card_again.send(chunk(0.5)).is_ok());
        {
            let core = engine.core.lock().unwrap();
            let sources: Vec<_> = core.sources.iter().filter(|s| s.uuid == "live-x").collect();
            assert_eq!(sources.len(), 1, "one source");
            assert!((sources[0].held_peak[0] - 0.25).abs() < 1e-6, "the same one, with what it held");
        }
        assert!(of_first.send(chunk(0.5)).is_err(), "the connection before is let go");
        assert!(of_second.send(chunk(0.5)).is_ok(), "and this one listened to");

        // Another format: afresh.
        let (third, of_third) = from(11, 44_100);
        engine.sync_live(vec![still("live-a", 3), still("card", 6), third]);
        let core = engine.core.lock().unwrap();
        let source = core.sources.iter().find(|s| s.uuid == "live-x").expect("its source");
        assert!(source.held_peak[0].abs() < 1e-6, "a new one");
        assert!(of_second.send(chunk(0.5)).is_err() && of_third.send(chunk(0.5)).is_ok());
    }

    /// A save goes by the inputs that are OPEN, as the mixer's look does.
    /// A source on air, its strip Off by hand with Audio Auto; its input
    /// replaced by another, on air, while the first stands in the scene
    /// unopened: the look sees an input new to the strip, on air, and
    /// switches it On — and so the save writes it. Taken for open, the
    /// unopened one would pass for the input the strip already knew.
    #[test]
    fn a_save_goes_by_the_inputs_that_are_open() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["a"])]);
        let on_main: HashMap<String, f32> = [("live-x".to_string(), 1.0)].into_iter().collect();
        engine.set_on_air(on_main.clone());
        engine.edit_source("live-x", |s| s.muted = true).unwrap();
        let follows = engine.auto_follows();
        let on_air: Vec<(String, Option<String>, bool)> =
            follows.iter().map(|(strip, follow)| (strip.clone(), follow.clone(), true)).collect();
        let scene = [("live-x".to_string(), vec!["b".to_string(), "a".to_string()], false)];
        let open = [("live-x".to_string(), vec!["b".to_string()])];
        let saved_muted = |open: Option<&[(String, Vec<String>)]>| {
            let view = SaveView {
                on_air: &on_air,
                open,
                ..SaveView::default()
            };
            let saved = engine.config_for_saving_with(&scene, &[], &view);
            saved.strips.iter().find(|s| s.uuid == "live-x").expect("its strip").muted
        };
        assert!(!saved_muted(Some(&open)), "the open input is new to the strip, and on air: On");
        assert!(saved_muted(None), "every input taken for open: the one it knew, Off as set");
        // As the mixer has it after its look, by the open input alone.
        engine.sync_live(vec![live("live-x", &["b"])]);
        engine.set_on_air(on_main);
        assert!(!strip_of(&engine, "live-x").unwrap().muted);
    }

    /// A capture card's strip is its layer's, found by its UUID or not at
    /// all. The settings loaded have it under the very layer the card
    /// sounds under: that input's strip, so at once — whatever the strip
    /// says of having the card's sound (`layers`, marked or not). It is
    /// not left as heard like a source's strip that names other inputs.
    #[test]
    fn a_running_cards_strip_in_the_settings_loaded_is_its_own_at_once() {
        for marked in [false, true] {
            let mut engine = AudioEngine::new();
            engine.sync_live(vec![live("card", &["card"])]);
            let mut show = engine.config().clone();
            show.live_by_source = true;
            let strip = show.strips.iter_mut().find(|s| s.uuid == "card").unwrap();
            strip.gain_db = -4.0;
            strip.layers = if marked { vec!["card".to_string()] } else { Vec::new() };
            engine.reload(show);
            let at_the_load = strip_of(&engine, "card").unwrap().gain_db;
            assert!((at_the_load + 4.0).abs() < 1e-6, "at the load (marked: {marked})");
            engine.note_inputs(&[], Some(&["card".to_string()]));
            engine
                .edit_source("card", |s| s.gain_db = -5.0)
                .expect("and it takes a command: not left as heard");
            engine.sync_live(vec![live("card", &["card"])]);
            assert!((strip_of(&engine, "card").unwrap().gain_db + 5.0).abs() < 1e-6, "its own after the look");
        }
    }

    /// A source's strip names the inputs showing the source now — kept at
    /// every look as they come and go, and none once the source has left.
    /// The strip a running input had is known for its own by them: an
    /// input added and the first removed, then settings loaded that have
    /// the source's strip for another input, the scene staying — the
    /// strip it had stands, by the input that shows the source now.
    #[test]
    fn a_strip_names_the_inputs_showing_its_source_now() {
        let names = |engine: &AudioEngine| strip_of(engine, "live-x").expect("its strip").layers;
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["a"])]);
        assert_eq!(names(&engine), ["a"]);
        engine.sync_live(vec![live("live-x", &["a", "b"])]);
        assert_eq!(names(&engine), ["a", "b"]);
        engine.sync_live(vec![live("live-x", &["b"])]);
        assert_eq!(names(&engine), ["b"]);
        engine
            .edit_source("live-x", |s| {
                s.auto = false;
                s.gain_db = -2.0;
            })
            .unwrap();
        let mut other = engine.config().clone();
        let theirs = other.strips.iter_mut().find(|s| s.uuid == "live-x").unwrap();
        theirs.gain_db = -11.0;
        theirs.layers = vec!["that show's input".to_string()];
        engine.load(other);
        engine.sync_live(vec![live("live-x", &["b"])]);
        let stands = strip_of(&engine, "live-x").unwrap();
        assert!((stands.gain_db + 2.0).abs() < 1e-6, "the strip it had, by the input showing it now");
        // The source gone: its strip stays with the show, and names none.
        engine.sync_live(Vec::new());
        assert!(names(&engine).is_empty(), "no input shows it");
    }

    /// The look-over of an older show gives a layer's strip only to a
    /// source that has none of its own.
    #[test]
    fn a_source_with_a_strip_of_its_own_is_not_given_a_layers() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["a"])]);
        engine
            .edit_source("live-x", |s| {
                s.auto = false;
                s.gain_db = -7.0;
            })
            .unwrap();
        // A strip under the layer's own id beside it, as an older Nida kept.
        let mut of_a = strip_of(&engine, "live-x").unwrap();
        of_a.uuid = "a".into();
        of_a.layers.clear();
        of_a.gain_db = -1.0;
        engine.config.strips.push(of_a);
        engine.config.live_by_source = false;
        let told = engine.adopt_layer_strips(&[("live-x".to_string(), vec!["a".to_string()], false)]);
        assert!(told.is_empty());
        let its: Vec<&AudioStripConfig> = engine.config().strips.iter().filter(|s| s.uuid == "live-x").collect();
        assert_eq!(its.len(), 1, "one strip, its own");
        assert!((its[0].gain_db + 7.0).abs() < 1e-6, "as it was set");
    }

    /// Of several inputs that come back together, the strip is as it was
    /// when the LAST of them to go went.
    #[test]
    fn inputs_back_together_find_the_strip_as_the_last_of_them_left_it() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["a", "b"])]);
        engine
            .edit_source("live-x", |s| {
                s.auto = false;
                s.muted = false;
            })
            .unwrap();
        engine.sync_live(vec![live("live-x", &["b"])]);
        engine.edit_source("live-x", |s| s.muted = true).unwrap();
        engine.sync_live(Vec::new());
        engine.sync_live(vec![live("live-x", &["a", "b"])]);
        assert!(strip_of(&engine, "live-x").unwrap().muted, "as when the last of them went: Off");
    }

    /// A command for a UUID that names nothing is for no strip — not for
    /// whatever sound happens to be there, a capture card's say.
    #[test]
    fn a_command_for_a_uuid_that_names_nothing_is_for_no_strip() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("card", &["card"])]);
        let before = strip_of(&engine, "card").unwrap();
        for looked in [false, true] {
            if looked {
                engine.note_inputs(&[], Some(&["card".to_string()]));
            }
            assert!(
                matches!(
                    engine.edit_source("no such input", |s| s.gain_db = -30.0),
                    Err(AudioMixError::NoSuchSource(_))
                ),
                "no such source (a command has looked: {looked})"
            );
            assert!(engine.set_solo("no such input", true).is_err());
        }
        assert_eq!(strip_of(&engine, "card").unwrap(), before, "the card's strip untouched");
    }

    /// The strip a running input had at a load, kept for it while the
    /// scene stays, is sent only where the show loaded has a bus.
    #[test]
    fn a_strip_held_over_a_load_is_sent_only_where_the_show_loaded_has_a_bus() {
        let mut engine = AudioEngine::new();
        let stage = engine.add_bus("Stage");
        engine.sync_live(vec![live("live-x", &["d1"])]);
        engine
            .edit_source("live-x", |s| {
                if !s.sends.contains(&stage) {
                    s.sends.push(stage.clone());
                }
            })
            .unwrap();
        // That show: no such bus, and the source's strip for another input.
        let mut other = engine.config().clone();
        other.buses.retain(|bus| bus.uuid != stage);
        let theirs = other.strips.iter_mut().find(|s| s.uuid == "live-x").unwrap();
        theirs.sends.retain(|bus| *bus != stage);
        theirs.layers = vec!["that show's input".to_string()];
        engine.load(other);
        engine.sync_live(vec![live("live-x", &["d1"])]);
        let its_own = strip_of(&engine, "live-x").unwrap();
        assert_eq!(its_own.layers, ["d1"], "the strip it had, the scene staying");
        assert!(!its_own.sends.contains(&stage), "not sent to a bus this show does not have");
    }

    /// The strip a running input had at a load stands only where its own
    /// input still shows the source and none of the show's does: the
    /// show's input come — beside it or in its place — the show's strip
    /// is the word; and shown by an input that is neither's, it is not
    /// this strip's either.
    #[test]
    fn a_strip_held_stands_for_its_own_input_alone() {
        let strip = |layers: &[&str]| {
            let layers = layers.iter().map(|layer| (*layer).to_string()).collect();
            AudioStripConfig::new_live("live-x".to_string(), Vec::new(), true, layers)
        };
        let shown = |layers: &[&str]| layers.iter().map(|layer| (*layer).to_string()).collect::<Vec<_>>();
        let its_own = strip(&["mine"]);
        let the_shows = [strip(&["theirs"])];
        assert!(held_stands(&the_shows, &its_own, &shown(&["mine"])), "its own input, and not the show's");
        assert!(!held_stands(&the_shows, &its_own, &shown(&["theirs"])), "the show's input came");
        assert!(!held_stands(&the_shows, &its_own, &shown(&["mine", "theirs"])), "both: the show's word");
        assert!(!held_stands(&the_shows, &its_own, &shown(&["another"])), "neither: not its own either");
        assert!(!held_stands(&the_shows, &its_own, &[]), "no input shows it");
    }

    /// What a save takes for the inputs a strip knew: of a running source,
    /// the ones the MIXER last saw showing it — not the ones its strip
    /// names, which settings loaded since may have put there; of a source
    /// not running, the ones its strip names. So a save before a look
    /// writes what the look will have.
    #[test]
    fn a_save_knows_a_strips_inputs_as_the_look_will() {
        // Running on a; its own settings loaded, naming a and b, On; then
        // switched Off. The scene now shows it by b alone: an input the
        // mixer has not seen — as the settings said of b, On.
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["a"])]);
        engine
            .edit_source("live-x", |s| {
                s.auto = false;
                s.muted = false;
            })
            .unwrap();
        let mut own = engine.config().clone();
        own.live_by_source = true;
        own.strips.iter_mut().find(|s| s.uuid == "live-x").unwrap().layers = vec!["a".to_string(), "b".to_string()];
        engine.reload(own);
        engine.note_inputs_now(&[("live-x".to_string(), vec!["a".to_string()])]);
        engine.edit_source("live-x", |s| s.muted = true).expect("its inputs as the mixer saw them");
        let by_b = [("live-x".to_string(), vec!["b".to_string()], false)];
        let saved = engine.config_for_saving(&by_b, &[]);
        assert!(!saved.strips.iter().find(|s| s.uuid == "live-x").unwrap().muted, "saved as the look will have it");
        engine.sync_live(vec![live("live-x", &["b"])]);
        assert!(!strip_of(&engine, "live-x").unwrap().muted, "as the mixer has it after its look");

        // Not running: a show opened, its source with Audio Auto saved On,
        // no sound of it yet — saved again as it was opened, by the input
        // its strip names.
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-y", &["c"])]);
        engine.set_on_air([("live-y".to_string(), 1.0)].into_iter().collect());
        let by_c = [("live-y".to_string(), vec!["c".to_string()], false)];
        let show = engine.config_for_saving(&by_c, &[]);
        let as_saved = show.strips.iter().find(|s| s.uuid == "live-y").expect("its strip").clone();
        assert!(as_saved.auto && !as_saved.muted, "on air with Audio Auto: saved On");
        let mut cold = AudioEngine::new();
        cold.load(show);
        let again = cold.config_for_saving(&by_c, &[]);
        let of_it = again.strips.iter().find(|s| s.uuid == "live-y").expect("its strip");
        assert!(of_it.auto && !of_it.muted, "saved again as it was opened");
    }

    /// What a show saves is marked as keeping strips by source, whatever
    /// the settings it was loaded from said. An older Nida's, loaded with
    /// no scene beside them — nothing looked over — are saved as this
    /// Nida's: unmarked, the sources' strips in the file would be read as
    /// carried along unread by an older one, and dropped.
    #[test]
    fn what_a_show_saves_is_marked_as_by_source() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["a"])]);
        let mut legacy = engine.config().clone();
        legacy.live_by_source = false;
        legacy.strips.retain(|s| s.uuid != "live-x");
        engine.load(legacy);
        assert!(!engine.config().live_by_source, "an older Nida's settings, not looked over");
        let saved = engine.config_for_saving(&[("live-x".to_string(), vec!["a".to_string()], false)], &[]);
        assert!(saved.live_by_source, "saved as this Nida's");
    }

    /// What a save forecasts of Audio Auto is by where the strip LOOKS —
    /// told of two places, it takes the one the strip follows, whichever
    /// is told first — and for a strip with Audio Auto alone: one switched
    /// by hand is saved as it is, wherever its picture.
    #[test]
    fn a_save_forecasts_audio_auto_where_the_strip_looks_and_for_no_strip_by_hand() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["a"])]);
        engine.edit_source("live-x", |s| s.follow = Some("led".to_string())).unwrap();
        assert!(strip_of(&engine, "live-x").unwrap().muted, "off air: Off");
        let scene = [("live-x".to_string(), vec!["a".to_string()], false)];
        let told = [
            ("live-x".to_string(), Some("led".to_string()), true),
            ("live-x".to_string(), None, false),
        ];
        let saved_muted = |engine: &AudioEngine, told: &[(String, Option<String>, bool)]| {
            let view = SaveView {
                on_air: told,
                ..SaveView::default()
            };
            let saved = engine.config_for_saving_with(&scene, &[], &view);
            saved.strips.iter().find(|s| s.uuid == "live-x").expect("its strip").muted
        };
        assert!(!saved_muted(&engine, &told), "on air where it looks: On");
        let turned = [told[1].clone(), told[0].clone()];
        assert!(!saved_muted(&engine, &turned), "whichever is told first");
        engine
            .edit_source("live-x", |s| {
                s.auto = false;
                s.muted = true;
            })
            .unwrap();
        assert!(saved_muted(&engine, &told), "switched by hand: Off, as it is set");
    }

    /// An older Nida's settings loaded while a source runs on two layers,
    /// one of which the file has a strip for: that strip is this input's
    /// word at once — the layer it has none for says nothing against it.
    #[test]
    fn an_older_files_strip_of_a_running_layer_is_not_gainsaid_by_a_layer_without_one() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["a", "x"])]);
        engine
            .edit_source("live-x", |s| {
                s.auto = false;
                s.gain_db = -2.0;
            })
            .unwrap();
        let mut legacy = engine.config().clone();
        legacy.live_by_source = false;
        let mut of_a = strip_of(&engine, "live-x").unwrap();
        of_a.uuid = "a".into();
        of_a.layers.clear();
        of_a.gain_db = -9.0;
        legacy.strips.retain(|s| s.uuid != "live-x");
        legacy.strips.push(of_a);
        engine.load(legacy);
        let at_the_load = strip_of(&engine, "live-x").expect("its strip").gain_db;
        assert!((at_the_load + 9.0).abs() < 1e-6, "as the file says of the layer it has, at once");
    }

    /// Settings of another show, which say nothing of a running source,
    /// and then the running show's own, which say nothing of it either,
    /// loaded one after the other before the mixer looks: the strip the
    /// other show left it without is not carried by its own — new live
    /// sound, as after the first load alone.
    #[test]
    fn the_shows_own_settings_do_not_carry_a_strip_another_shows_left_without() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["a"])]);
        engine.edit_source("live-x", |s| s.gain_db = -6.0).unwrap();
        let mut says_nothing = engine.config().clone();
        says_nothing.strips.retain(|s| s.uuid != "live-x");
        engine.load(says_nothing.clone());
        engine.reload(says_nothing);
        engine.sync_live(vec![live("live-x", &["a"])]);
        let new = strip_of(&engine, "live-x").expect("a strip, made at the look");
        assert!(new.gain_db.abs() < 1e-6, "a new one, not the one it had before the other show");
    }

    /// A sound said to be handed over from a strip under which ANOTHER
    /// sound runs is not that one: nothing is taken along.
    #[test]
    fn a_sound_said_handed_over_from_another_sound_takes_nothing_along() {
        let (tx, rx) = crossbeam_channel::unbounded::<crate::audio::PcmChunk>();
        let mut under_a = live("a", &["a"]);
        under_a.key = 7;
        under_a.feed = Some(LiveFeed {
            rx,
            rate: 48_000,
            channels: 2,
        });
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![under_a]);
        let mut another = live("b", &["b"]);
        another.key = 99;
        another.was = Some("a".to_string());
        engine.sync_live(vec![another]);
        let core = engine.core.lock().unwrap();
        assert!(!core.sources.iter().any(|s| s.uuid == "b"), "the sound that ran under a is not b's");
        let chunk = crate::audio::PcmChunk {
            samples: vec![0.0; 4],
            lost_before: 0,
        };
        assert!(tx.send(chunk).is_err(), "it went with its input");
    }

    /// A card's strip that goes with its sound to an input that had none
    /// is the one saved as having the card's sound — not a strip another
    /// of the card's inputs has from when it had the sound before.
    #[test]
    fn a_strip_that_goes_with_a_cards_sound_is_the_one_saved_as_having_it() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("c", &["c"])]);
        engine.sync_live(vec![live("a", &["a"])]);
        assert!(engine.card_strip_had("a") > engine.card_strip_had("c"), "under a now, under c before");
        assert!(strip_of(&engine, "c").is_some(), "c's strip stays");
        // a removed in the same batch as the save: its sound goes to b,
        // which has no strip — with its strip.
        let handed = [("a".to_string(), "b".to_string())];
        let holders = ["b".to_string()];
        let view = SaveView {
            handed: &handed,
            holders: &holders,
            ..SaveView::default()
        };
        let its_inputs = [vec!["b".to_string(), "c".to_string()]];
        let saved = engine.config_for_saving_with(&[], &its_inputs, &view);
        let says = |layer: &str| {
            let strip = saved.strips.iter().find(|s| s.uuid == layer && !s.is_a_copy());
            strip.map(|s| s.layers.iter().any(|l| l == layer))
        };
        assert_eq!(says("b"), Some(true), "the strip gone with the sound: the card's");
        assert_eq!(says("c"), Some(false), "the one from before: not");
    }

    /// A running source of which another show's settings say nothing has
    /// no strip in them: the mixer's look makes it one — new live sound —
    /// though nothing else of its sound has changed.
    #[test]
    fn a_running_source_the_show_loaded_has_no_strip_for_gets_a_new_one_at_the_look() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["a"])]);
        engine.edit_source("live-x", |s| s.gain_db = -6.0).unwrap();
        let mut another = engine.config().clone();
        another.strips.retain(|s| s.uuid != "live-x");
        engine.load(another);
        engine.sync_live(vec![live("live-x", &["a"])]);
        let new = strip_of(&engine, "live-x").expect("a strip, made at the look");
        assert!(new.gain_db.abs() < 1e-6 && new.auto && new.muted, "new live sound, not the one it had");
    }

    /// A save before the mixer's look, the scene before staying under
    /// settings that have the source's strip for another input: the strip
    /// the running input had is what is saved — and, with Audio Auto on
    /// it, as Audio Auto will have it by where IT looks, though the show's
    /// strip has no Audio Auto: its picture gone from Main, Off.
    #[test]
    fn a_held_strip_is_saved_as_its_own_audio_auto_will_have_it() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["a"])]);
        let on_main = |level: f32| -> HashMap<String, f32> { [("live-x".to_string(), level)].into_iter().collect() };
        engine.set_on_air(on_main(1.0));
        assert!(!strip_of(&engine, "live-x").unwrap().muted, "on Main with Audio Auto: On");
        let mut other = engine.config().clone();
        let theirs = other.strips.iter_mut().find(|s| s.uuid == "live-x").unwrap();
        theirs.auto = false;
        theirs.muted = false;
        theirs.layers = vec!["that show's input".to_string()];
        engine.load(other);
        let follows = engine.auto_follows();
        assert_eq!(follows.len(), 1, "where the strip it had looks: {follows:?}");
        let scene = [("live-x".to_string(), vec!["a".to_string()], false)];
        for now in [false, true] {
            let on_air: Vec<(String, Option<String>, bool)> =
                follows.iter().map(|(strip, follow)| (strip.clone(), follow.clone(), now)).collect();
            let view = SaveView {
                on_air: &on_air,
                ..SaveView::default()
            };
            let saved = engine.config_for_saving_with(&scene, &[], &view);
            let of_it = saved.strips.iter().find(|s| s.uuid == "live-x").expect("its strip");
            assert!(of_it.auto, "the strip it had, with Audio Auto");
            assert_eq!(!of_it.muted, now, "as Audio Auto will have it (on Main: {now})");
        }
    }

    /// What a show saves: each source's strip with the layers the scene
    /// shows the source by now, whatever the mixer last saw — a strip whose
    /// source the scene has not claims no layer. And for a Nida from before
    /// strips were the sources' own, a copy under the UUID of each layer
    /// that has no strip of its own, so that a source switched Off here is
    /// not given a new strip with Audio Auto there; the strips that Nida
    /// kept itself are left as it had them.
    #[test]
    fn a_show_saves_each_strip_with_its_layers_and_a_copy_for_a_layer_that_has_none() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["a", "b"]), live("live-gone", &["g"])]);
        engine
            .edit_source("live-x", |s| {
                s.auto = false;
                s.gain_db = -7.0;
            })
            .unwrap();
        // An older Nida's own strip for one of the layers — the one the
        // source's strip was read from when its show was opened here.
        let mut theirs = strip_of(&engine, "live-x").unwrap();
        theirs.uuid = "a".into();
        theirs.layers.clear();
        engine.config.strips.push(theirs);
        // The scene since the mixer's last look: b gone, c come; the other
        // source's input removed.
        let scene = vec![("live-x".to_string(), vec!["a".to_string(), "c".to_string()], false)];
        let saved = engine.config_for_saving(&scene, &[]);
        assert!(saved.live_by_source, "marked as by source");
        let of = |config: &AudioMixConfig, uuid: &str| config.strips.iter().find(|s| s.uuid == uuid).cloned();
        assert_eq!(of(&saved, "live-x").unwrap().layers, vec!["a".to_string(), "c".to_string()]);
        assert!(of(&saved, "live-gone").unwrap().layers.is_empty(), "no layer shows it");
        let kept = of(&saved, "a").expect("the older Nida's own");
        assert!(!kept.is_a_copy() && (kept.gain_db + 7.0).abs() < 1e-6, "left as that Nida had it");
        let copy = of(&saved, "c").expect("a copy for the layer that had none");
        assert!(copy.muted && !copy.auto && (copy.gain_db + 7.0).abs() < 1e-6, "as the source's strip");
        assert!(of(&saved, "b").is_none() && of(&saved, "g").is_none(), "none for a layer gone");
        assert!(of(engine.config(), "c").is_none(), "the mixer's own settings are not touched");

        // Opened again here and saved again, the strip changed: the copy is
        // brought up to date — one of it — and the older Nida's own, which
        // now says what the strip WAS, is replaced by one too.
        engine.load(saved);
        engine.sync_live(vec![live("live-x", &["a", "c"])]);
        engine.edit_source("live-x", |s| s.gain_db = -3.0).unwrap();
        let again = engine.config_for_saving(&scene, &[]);
        assert_eq!(again.strips.iter().filter(|s| s.uuid == "c").count(), 1);
        assert!((of(&again, "c").unwrap().gain_db + 3.0).abs() < 1e-6, "up to date");
        assert_eq!(again.strips.iter().filter(|s| s.uuid == "a").count(), 1);
        let replaced = of(&again, "a").unwrap();
        assert!(replaced.is_a_copy() && (replaced.gain_db + 3.0).abs() < 1e-6, "as the strip is now");

        // The case that matters most: an older show's one input, On there,
        // switched Off here and saved — Off for that Nida too, not the On
        // it kept itself. (And left alone while nothing was changed.)
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-m", &["m"])]);
        engine
            .edit_source("live-m", |s| {
                s.auto = false;
                s.muted = false;
            })
            .unwrap();
        let mut its_own = strip_of(&engine, "live-m").unwrap();
        its_own.uuid = "m".into();
        its_own.layers.clear();
        engine.config.strips.push(its_own);
        let scene = vec![("live-m".to_string(), vec!["m".to_string()], false)];
        let unchanged = engine.config_for_saving(&scene, &[]);
        assert!(!of(&unchanged, "m").unwrap().is_a_copy() && !of(&unchanged, "m").unwrap().muted);
        engine.edit_source("live-m", |s| s.muted = true).unwrap();
        let switched_off = engine.config_for_saving(&scene, &[]);
        assert_eq!(switched_off.strips.iter().filter(|s| s.uuid == "m").count(), 1);
        assert!(of(&switched_off, "m").unwrap().muted, "Off there too");
        // With Audio Auto on as well: switched Off by hand here is Off in
        // what that Nida reads, not the On it kept.
        for strip in &mut engine.config.strips {
            if strip.uuid == "live-m" || strip.uuid == "m" {
                strip.auto = true;
                strip.muted = false;
            }
        }
        engine.edit_source("live-m", |s| s.muted = true).unwrap();
        let by_hand = engine.config_for_saving(&scene, &[]);
        assert!(of(&by_hand, "m").unwrap().muted && of(&by_hand, "m").unwrap().auto, "Off, with Audio Auto");
    }

    /// A show saved while a source's input is one the mixer has not heard
    /// yet — the input it was On with removed, the source added again and
    /// silent so far, or replaced since the mixer last looked: the strip is
    /// saved as the new input will find it, Off — not On for a layer it was
    /// never On with. A removal undone, and saved before its sound is back:
    /// as it was with that layer.
    #[test]
    fn a_strip_is_saved_as_the_input_the_scene_has_will_find_it() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["a"])]);
        engine
            .edit_source("live-x", |s| {
                s.auto = false;
                s.muted = false;
            })
            .unwrap();
        let on = |config: &AudioMixConfig| !config.strips.iter().find(|s| s.uuid == "live-x").unwrap().muted;
        let scene = |layer: &str| vec![("live-x".to_string(), vec![layer.to_string()], false)];
        assert!(on(&engine.config_for_saving(&scene("a"), &[])), "the input it is On with: On");
        assert!(
            !on(&engine.config_for_saving(&scene("b"), &[])),
            "replaced since the mixer last looked: Off for the new one"
        );
        // The input removed, and the mixer has seen it go. The source added
        // again, with no sound so far.
        engine.sync_live(Vec::new());
        let saved = engine.config_for_saving(&scene("b"), &[]);
        assert!(!on(&saved), "added again, not heard yet: Off");
        assert!(
            saved.strips.iter().find(|s| s.uuid == "b").expect("its copy").muted,
            "and Off for the older Nida"
        );
        let mut opened = AudioEngine::new();
        opened.load(saved);
        opened.sync_live(vec![live("live-x", &["b"])]);
        assert!(strip_of(&opened, "live-x").unwrap().muted, "Off when its sound comes");
        // The removal undone instead, saved before its sound is back.
        assert!(on(&engine.config_for_saving(&scene("a"), &[])), "its own input back: as it was with it");
        assert!(on(engine.config()), "the mixer's own strip is not touched by a save");
    }

    /// The copies for the older Nida, which plays every layer's strip. Of a
    /// source On by hand ONE copy is On — an NDI source's first layer's —
    /// and none where that Nida has a strip of its own, On, for one of the
    /// source's layers: the source once, not twice. A stream has one sink
    /// there whichever layer holds it: all its copies are as the strip.
    /// With Audio Auto each
    /// layer's is as the strip, that Nida switching each by its own
    /// picture. A source the scene has that has not sounded yet, in a show
    /// where new live sound starts off: a strip for each of its layers
    /// that says so, where that Nida would make one with Audio Auto — a
    /// capture card's too. Copies for layers gone are not kept from one
    /// save to the next; and this Nida keeps none when it loads.
    #[test]
    fn the_copies_for_an_older_nida_play_a_source_once_and_start_off_where_the_show_says() {
        let mut engine = AudioEngine::new();
        engine.set_live_starts_off(true);
        engine.sync_live(vec![
            live("live-x", &["a", "b"]),
            live("live-y", &["c", "d"]),
            live("live-stream", &["e", "f"]),
            live("live-w", &["g", "h"]),
        ]);
        for by_hand in ["live-x", "live-stream", "live-w"] {
            engine.edit_source(by_hand, |s| s.muted = false).unwrap();
        }
        engine
            .edit_source("live-y", |s| {
                s.auto = true;
                s.muted = false;
            })
            .unwrap();
        // That Nida's own strip for one layer of the last source: Off there.
        let mut its_own = strip_of(&engine, "live-w").unwrap();
        its_own.uuid = "h".into();
        its_own.layers.clear();
        its_own.muted = true;
        engine.config.strips.push(its_own);
        let layers = |of: &[&str]| of.iter().map(|l| (*l).to_string()).collect::<Vec<_>>();
        let scene = vec![
            ("live-x".to_string(), layers(&["a", "b"]), false),
            ("live-y".to_string(), layers(&["c", "d"]), false),
            ("live-stream".to_string(), layers(&["e", "f"]), true),
            ("live-w".to_string(), layers(&["g", "h"]), false),
            ("live-quiet".to_string(), layers(&["q"]), false),
        ];
        let card = vec![vec!["card".to_string()]];
        let saved = engine.config_for_saving(&scene, &card);
        let of = |config: &AudioMixConfig, uuid: &str| config.strips.iter().find(|s| s.uuid == uuid).cloned();
        let on = |config: &AudioMixConfig, uuid: &str| !of(config, uuid).expect("a strip").muted;
        assert!(on(&saved, "a") && !on(&saved, "b"), "an NDI source On by hand: its first layer");
        assert!(on(&saved, "e") && on(&saved, "f"), "a stream: every layer's, one sink there whichever holds it");
        assert!(on(&saved, "c") && on(&saved, "d"), "Audio Auto: each as the strip");
        assert!(on(&saved, "g") && !on(&saved, "h"), "that Nida's own is Off there: the other layer's is the one");
        for quiet in ["q", "card"] {
            let strip = of(&saved, quiet).expect("a strip for what has not sounded yet");
            assert!(strip.muted && !strip.auto, "{quiet}: off, no Audio Auto, as the show starts live sound");
        }
        let said = of(&saved, "live-quiet").expect("the show says of it what it says of new live sound");
        assert!(said.muted && !said.auto && said.layers == layers(&["q"]));
        assert_eq!(of(&saved, "card").unwrap().layers, layers(&["card"]), "a card's strip is its layer's here too");
        assert!(of(engine.config(), "live-quiet").is_none(), "(the mixer's own settings are not touched)");

        // That Nida's own strip On by hand: it plays the source through it,
        // and no copy is to play it again.
        engine.config.strips.iter_mut().find(|s| s.uuid == "h").unwrap().muted = false;
        let heard_already = engine.config_for_saving(&scene, &card);
        assert!(!on(&heard_already, "g") && on(&heard_already, "h"), "once: through that Nida's own");
        engine.config.strips.iter_mut().find(|s| s.uuid == "h").unwrap().muted = true;

        // A stream that Nida has a strip of its own for on ONE layer, Off:
        // it may feed the other. Both get the strip as it is here.
        let mut earlier = strip_of(&engine, "live-stream").unwrap();
        earlier.uuid = "e".into();
        earlier.layers.clear();
        earlier.muted = true;
        engine.config.strips.push(earlier);
        let stream = engine.config_for_saving(&scene, &card);
        assert!(on(&stream, "e") && on(&stream, "f"), "whichever layer that Nida feeds");
        assert_eq!(stream.strips.iter().filter(|s| s.uuid == "e").count(), 1, "its own replaced");
        engine.config.strips.retain(|s| s.uuid != "e");

        // A capture card on two layers, the second holding its strip: for
        // that Nida, which gives the card's sound to the first, a copy of
        // it under the first — and none kept by this one when it loads.
        let mut held = strip_of(&engine, "live-x").unwrap();
        held.uuid = "cam-2".into();
        held.layers.clear();
        held.gain_db = -12.0;
        engine.config.strips.push(held);
        let two = vec![vec!["cam-1".to_string(), "cam-2".to_string()]];
        let cards = engine.config_for_saving(&scene, &two);
        let copy = of(&cards, "cam-1").expect("a copy for the layer that Nida gives it to");
        assert!((copy.gain_db + 12.0).abs() < 1e-6 && copy.is_a_copy(), "as the layer that has it");
        let mut reopened = AudioEngine::new();
        reopened.load(cards);
        assert!(of(reopened.config(), "cam-1").is_none() && of(reopened.config(), "cam-2").is_some());
        engine.config.strips.retain(|s| s.uuid != "cam-2");

        let mut opened = AudioEngine::new();
        opened.load(saved);
        // (h among them: that Nida's own strip no longer said what the
        // source's says, and was replaced by a copy.)
        assert!(
            ["a", "b", "c", "d", "e", "f", "g", "h", "q"].iter().all(|uuid| of(opened.config(), uuid).is_none()),
            "this Nida keeps none of the copies"
        );
        assert!(of(opened.config(), "card").is_some(), "a card's strip is its own");
        assert!(of(opened.config(), "live-quiet").is_some(), "and has what the show says of the quiet source");
        opened.sync_live(vec![live("live-x", &["a"]), live("live-y", &["c", "d"])]);
        let again = opened.config_for_saving(&[("live-x".to_string(), layers(&["a"]), false), scene[1].clone()], &[]);
        assert!(of(&again, "a").is_some() && of(&again, "c").is_some(), "made anew for the layers there");
        assert!(of(&again, "b").is_none() && of(&again, "q").is_none(), "none for a layer gone");

        engine.set_live_starts_off(false);
        let with_auto = engine.config_for_saving(&scene, &card);
        assert!(
            of(&with_auto, "q").is_none() && of(&with_auto, "card").is_none() && of(&with_auto, "live-quiet").is_none(),
            "new live sound with Audio Auto: as that Nida starts it anyway, and nothing said of it here"
        );
    }

    /// A show where new live sound starts off, saved while a source in it
    /// has not sounded yet, and a copy of it in which that source has since
    /// been switched On: the original opened over the running copy has the
    /// source Off at once — it says so of every such source. A show that
    /// starts new live sound with Audio Auto says nothing of it: the
    /// source is new live sound to it, as when it is opened cold — heard
    /// as it is till the mixer looks, then under a new strip, off till
    /// Audio Auto sees it on air. The copy's On does not go with it.
    #[test]
    fn a_show_that_starts_live_sound_off_says_so_of_a_source_not_heard_yet() {
        for starts_off in [true, false] {
            let mut engine = AudioEngine::new();
            engine.set_live_starts_off(starts_off);
            let scene = vec![("live-x".to_string(), vec!["a".to_string()], false)];
            let original = engine.config_for_saving(&scene, &[]);
            // The copy: its sound comes, and it is switched On by hand.
            engine.sync_live(vec![live("live-x", &["a"])]);
            engine
                .edit_source("live-x", |s| {
                    s.auto = false;
                    s.muted = false;
                })
                .unwrap();
            engine.load(original);
            assert_eq!(
                strip_of(&engine, "live-x").map(|s| s.muted),
                starts_off.then_some(true),
                "at the load (the show starts live sound off: {starts_off})"
            );
            engine.sync_live(vec![live("live-x", &["a"])]);
            let after = strip_of(&engine, "live-x").expect("its strip");
            assert!(after.muted, "Off after the look, either way");
            assert_eq!(after.auto, !starts_off, "new live sound, as the show starts it");
        }
    }

    /// An older Nida's show loaded while a source in it runs: at the load
    /// itself the source is as the strips of its running layers say — never
    /// On where it is Off now, and a running layer the file has no strip
    /// for says nothing: a stream On in both shows is not cut for the
    /// moment — and the show's own layers decide when its scene is there.
    /// A stream on two layers, one's strip On by hand and the other's Off,
    /// or one without a strip: Off then, and told.
    #[test]
    fn an_older_shows_running_source_is_as_heard_at_the_load_and_the_shows_after() {
        let both = [("live-s".to_string(), vec!["a".to_string(), "b".to_string()], true)];
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-s", &["a", "b"])]);
        engine
            .edit_source("live-s", |s| {
                s.auto = false;
                s.muted = false;
            })
            .unwrap();
        let of_layer = |engine: &AudioEngine, layer: &str, muted: bool| {
            let mut strip = strip_of(engine, "live-s").unwrap();
            strip.uuid = layer.into();
            strip.layers.clear();
            strip.muted = muted;
            strip.gain_db = -4.0;
            strip
        };
        let mut legacy = engine.config().clone();
        legacy.live_by_source = false;
        legacy.strips.push(of_layer(&engine, "a", false));
        legacy.strips.push(of_layer(&engine, "b", true));
        engine.load(legacy.clone());
        assert!(!strip_of(&engine, "live-s").unwrap().muted, "at the load: heard as it is, one of them On");
        assert_eq!(engine.adopt_layer_strips(&both), vec!["live-s".to_string()], "told");
        let after = strip_of(&engine, "live-s").unwrap();
        assert!(after.muted && !after.auto, "one On, one Off: Off, the scene there");
        assert!((after.gain_db + 4.0).abs() < 1e-6, "the show's strip, to be looked at");

        // The stream Off here, on one of the two layers, whose strip says
        // On: not On at the load, nor after.
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-s", &["a"])]);
        engine.edit_source("live-s", |s| s.auto = false).unwrap();
        assert!(strip_of(&engine, "live-s").unwrap().muted, "Off");
        engine.load(legacy.clone());
        assert!(strip_of(&engine, "live-s").unwrap().muted, "not On at the load for the layer left");
        engine.adopt_layer_strips(&both);
        assert!(strip_of(&engine, "live-s").unwrap().muted, "the show's two say differently: Off");

        // The show has one of the two running layers alone, On there, and
        // the stream is On: never cut — not at the load, where the other
        // running layer has no strip, nor after.
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-s", &["a", "b"])]);
        engine
            .edit_source("live-s", |s| {
                s.auto = false;
                s.muted = false;
            })
            .unwrap();
        let mut only_b = legacy.clone();
        only_b.strips.retain(|s| s.uuid != "a");
        only_b.strips.iter_mut().find(|s| s.uuid == "b").unwrap().muted = false;
        engine.load(only_b);
        assert!(!strip_of(&engine, "live-s").unwrap().muted, "On through the load");
        let told = engine.adopt_layer_strips(&[("live-s".to_string(), vec!["b".to_string()], true)]);
        assert!(told.is_empty() && !strip_of(&engine, "live-s").unwrap().muted, "and On in the show");

        // The same with a strip left in the file for the other running
        // layer — an input the show had once — set differently: which of
        // the two the show means is not known at the load. On as it is
        // heard, with the level it has; and then as the show has its own
        // layer — On, or (both of them saying Off) Off.
        for both_off in [false, true] {
            let mut engine = AudioEngine::new();
            engine.sync_live(vec![live("live-s", &["a", "b"])]);
            engine
                .edit_source("live-s", |s| {
                    s.auto = false;
                    s.muted = false;
                    s.gain_db = -1.0;
                })
                .unwrap();
            let mut with_one_left = legacy.clone();
            let of_a = with_one_left.strips.iter_mut().find(|s| s.uuid == "a").unwrap();
            of_a.gain_db = -12.0;
            of_a.muted = true;
            with_one_left.strips.iter_mut().find(|s| s.uuid == "b").unwrap().muted = both_off;
            engine.load(with_one_left);
            let at_the_load = strip_of(&engine, "live-s").unwrap();
            assert!(!at_the_load.muted, "at the load: as it is heard (both Off: {both_off})");
            assert!((at_the_load.gain_db + 1.0).abs() < 1e-6, "as it is heard: {}", at_the_load.gain_db);
            let told = engine.adopt_layer_strips(&[("live-s".to_string(), vec!["b".to_string()], true)]);
            let in_the_show = strip_of(&engine, "live-s").unwrap();
            assert!(told.is_empty() && in_the_show.muted == both_off, "the show's own layer's");
            assert!((in_the_show.gain_db + 4.0).abs() < 1e-6, "with its level: {}", in_the_show.gain_db);
        }

        // The last layer without a strip (added there while the stream was
        // quiet): the earlier layer's On is not the stream's — the last
        // may have been the one fed, under a new strip. Off, and told.
        let mut cold = AudioEngine::new();
        legacy.strips.retain(|s| s.uuid != "b");
        cold.load(legacy);
        let told = cold.adopt_layer_strips(&both);
        assert_eq!(told, vec!["live-s".to_string()], "told");
        cold.sync_live(vec![live("live-s", &["a", "b"])]);
        let given = strip_of(&cold, "live-s").expect("its strip");
        assert!(given.muted && !given.auto, "Off, without Audio Auto, till the operator has looked");
    }

    /// An older Nida's show loaded while a stream runs on a layer the file
    /// has a strip for — and the show's own scene has the stream on other
    /// layers, without strips: the strip taken at the load for the running
    /// layer is not the show's word once its scene is there. Its layers
    /// have none: the stream gets a new one, off till it goes on air — it
    /// does not stay On. Where the show has that layer too and another
    /// without a strip, which was fed is not known: Off, and told.
    #[test]
    fn a_strip_taken_at_a_load_goes_if_the_shows_own_layers_have_none() {
        let stream = |decks: &[&str]| live("live-s", decks);
        let running_on_a = || {
            let mut engine = AudioEngine::new();
            engine.sync_live(vec![stream(&["a"])]);
            engine
                .edit_source("live-s", |s| {
                    s.auto = false;
                    s.muted = false;
                })
                .unwrap();
            let mut legacy = engine.config().clone();
            legacy.live_by_source = false;
            let mut of_a = strip_of(&engine, "live-s").unwrap();
            of_a.uuid = "a".into();
            of_a.layers.clear();
            legacy.strips.push(of_a);
            engine.load(legacy);
            assert!(!strip_of(&engine, "live-s").unwrap().muted, "as it is, at the load");
            engine
        };
        let layers = |of: &[&str]| of.iter().map(|l| (*l).to_string()).collect::<Vec<_>>();

        let mut engine = running_on_a();
        let told = engine.adopt_layer_strips(&[("live-s".to_string(), layers(&["c", "d"]), true)]);
        assert!(told.is_empty());
        engine.sync_live(vec![stream(&["c", "d"])]);
        let new = strip_of(&engine, "live-s").expect("a new strip");
        assert!(new.muted && new.auto, "off till it goes on air, as that Nida's new strip was");
        assert_eq!(engine.config().strips.iter().filter(|s| s.uuid == "live-s").count(), 1);

        let mut engine = running_on_a();
        let told = engine.adopt_layer_strips(&[("live-s".to_string(), layers(&["a", "b"]), true)]);
        assert_eq!(told, vec!["live-s".to_string()], "one of its layers has no strip: told");
        engine.sync_live(vec![stream(&["a", "b"])]);
        let given = strip_of(&engine, "live-s").expect("its strip");
        assert!(given.muted && !given.auto, "Off, without Audio Auto");
    }

    /// A strip takes commands only while the inputs showing its source are
    /// exactly the ones the mixer last saw. One added, removed, brought
    /// back, exchanged — or a show opened with the source on another, or
    /// no input left: whose strip it is to be, and what it is for the
    /// inputs there then, is for the mixer to say at its next look. Till
    /// then a command for it is refused, as an older Nida refused one for
    /// a layer its mixer had not seen, and nothing of it is taken. A
    /// change undone within the batch, or the mixer's look, and the strip
    /// has its commands again.
    #[test]
    fn a_strip_takes_commands_only_while_its_inputs_are_as_the_mixer_saw_them() {
        let scene = |decks: &[&str]| {
            vec![
                (
                    "live-x".to_string(),
                    decks.iter().map(|d| (*d).to_string()).collect::<Vec<_>>(),
                ),
                ("live-y".to_string(), vec!["m".to_string()]),
            ]
        };
        let with_two = || {
            let mut engine = AudioEngine::new();
            engine.sync_live(vec![live("live-x", &["a", "b"]), live("live-y", &["m"])]);
            engine.edit_source("live-x", |s| s.auto = false).unwrap();
            engine
        };
        let refused = |engine: &mut AudioEngine, what: &str| {
            let before = strip_of(engine, "live-x").unwrap();
            let changed = |tried: Result<(), AudioMixError>| matches!(tried, Err(AudioMixError::InputsChanged(_)));
            assert!(changed(engine.edit_source("live-x", |s| s.muted = false)), "{what}: On");
            assert!(changed(engine.edit_source("live-x", |s| s.sends.clear())), "{what}: a send");
            assert!(changed(engine.edit_source("live-x", |s| s.auto = true)), "{what}: Audio Auto");
            assert!(changed(engine.set_solo("live-x", true)), "{what}: solo");
            assert_eq!(strip_of(engine, "live-x").unwrap(), before, "{what}: nothing taken");
            assert!(!engine.solos.contains("live-x"), "{what}: not soloed");
            engine.edit_source("live-y", |s| s.gain_db = -1.0).expect("another source's strip is as ever");
        };
        for (what, now) in [
            ("an input added", &["a", "b", "c"][..]),
            ("one removed", &["b"][..]),
            ("one exchanged", &["a", "c"][..]),
            ("both exchanged", &["c", "d"][..]),
            ("none left", &[][..]),
        ] {
            let mut engine = with_two();
            engine.note_inputs_now(&scene(now));
            refused(&mut engine, what);
            // Undone within the batch: its commands again.
            engine.note_inputs_now(&scene(&["b", "a"]));
            engine.edit_source("live-x", |s| s.gain_db = -3.0).expect("as the mixer saw it");
            engine.set_solo("b", true).expect("by an input of it");
        }

        // By an input's name: the one left and one just come name the
        // source's strip — which takes no command now, to be sent again;
        // one that is gone names no strip at all.
        let mut engine = with_two();
        engine.note_inputs_now(&scene(&["b", "c"]));
        for input in ["b", "c"] {
            assert!(
                matches!(engine.edit_source(input, |s| s.gain_db = -3.0), Err(AudioMixError::InputsChanged(_))),
                "by {input}: to be sent again"
            );
        }
        assert!(
            matches!(engine.edit_source("a", |s| s.gain_db = -9.0), Err(AudioMixError::NoSuchSource(_))),
            "by the input that is gone: no strip"
        );
        assert!(strip_of(&engine, "live-x").unwrap().gain_db.abs() < 1e-6, "nothing taken");

        // Refused, and after the mixer's look taken — for the inputs there.
        let mut engine = with_two();
        engine.note_inputs_now(&scene(&["c"]));
        refused(&mut engine, "before the look");
        engine.sync_live(vec![live("live-x", &["c"]), live("live-y", &["m"])]);
        engine.edit_source("live-x", |s| s.muted = false).expect("seen by the mixer");
        assert!(!strip_of(&engine, "live-x").unwrap().muted);

        // Its show's settings loaded again, saying nothing of the source,
        // which the scene has on another input: the strip it has was the
        // input's before.
        // (Every source carried over that load waits for the look, the
        // one whose inputs are as they were too.)
        let mut engine = with_two();
        let mut again = engine.config().clone();
        again.strips.clear();
        engine.reload(again);
        engine.note_inputs_now(&scene(&["c"]));
        for strip in ["live-x", "live-y"] {
            assert!(
                matches!(engine.edit_source(strip, |s| s.muted = false), Err(AudioMixError::InputsChanged(_))),
                "its show loaded again: {strip} waits for the look"
            );
            assert!(matches!(engine.set_solo(strip, true), Err(AudioMixError::InputsChanged(_))));
        }
        assert!(strip_of(&engine, "live-x").unwrap().muted, "nothing taken");

        // No command has looked at the scene (an edit not by a command):
        // as the mixer has it.
        let mut engine = with_two();
        engine.edit_source("live-x", |s| s.muted = false).expect("as the mixer has it");
    }

    /// A source left as it is heard at a load takes no command till the
    /// mixer has looked — whose strip it is to be, the look says: nothing
    /// is taken for a strip that may go, or be lost to a load that follows
    /// in the same batch. The show's own settings loaded again, saying
    /// nothing of it: after the look the strip it has is its strip — shown
    /// still by its input — and takes commands; shown by another input, it
    /// goes, and the source has a new one. Another show's settings: new
    /// live sound to that show, whatever its inputs.
    #[test]
    fn a_source_left_as_heard_takes_no_command_till_the_look() {
        let loaded = |same_show: bool| {
            let mut engine = AudioEngine::new();
            engine.sync_live(vec![live("live-x", &["a"])]);
            engine.edit_source("live-x", |s| s.gain_db = -7.0).unwrap();
            let mut settings = engine.config().clone();
            settings.strips.clear();
            if same_show {
                engine.reload(settings);
            } else {
                engine.load(settings);
            }
            engine
        };
        let only_a = vec![("live-x".to_string(), vec!["a".to_string()])];
        for same_show in [true, false] {
            let mut engine = loaded(same_show);
            assert_eq!(strip_of(&engine, "live-x").is_some(), same_show, "carried by its own show alone");
            engine.note_inputs_now(&only_a);
            for by in ["live-x", "a"] {
                assert!(
                    matches!(engine.edit_source(by, |s| s.balance = 0.5), Err(AudioMixError::InputsChanged(_))),
                    "before the look, by {by} (the same show: {same_show})"
                );
                assert!(matches!(engine.set_solo(by, true), Err(AudioMixError::InputsChanged(_))));
            }
            engine.sync_live(vec![live("live-x", &["a"])]);
            let strip = strip_of(&engine, "live-x").expect("its strip");
            if same_show {
                assert!((strip.gain_db + 7.0).abs() < 1e-6, "the strip it had: {}", strip.gain_db);
            } else {
                assert!(strip.gain_db.abs() < 1e-6 && strip.auto && strip.muted, "new live sound to that show");
            }
            engine.note_inputs_now(&only_a);
            engine.edit_source("live-x", |s| s.balance = 0.5).expect("after the look: taken");
        }
        // Its own show loaded again, the source on another input by the
        // look: the strip it had goes with the input it was.
        let mut engine = loaded(true);
        engine.sync_live(vec![live("live-x", &["b"])]);
        let strip = strip_of(&engine, "live-x").expect("a strip");
        assert!(strip.gain_db.abs() < 1e-6, "a new one for the show's input: {}", strip.gain_db);
    }

    /// An older Nida's show whose stream has one layer's strip On by hand
    /// and the other's Off, opened here — Off, and told — and saved: that
    /// Nida's two strips do not stand, though nothing was changed here.
    /// Which of them it would play is as its sink falls; both are saved as
    /// the stream is here, Off. An NDI source's set differently likewise.
    #[test]
    fn strips_an_older_nida_kept_differently_are_saved_as_set_here() {
        let layers = |of: &[&str]| of.iter().map(|l| (*l).to_string()).collect::<Vec<_>>();
        let mut made = AudioEngine::new();
        made.sync_live(vec![live("live-s", &["a", "b"])]);
        made.edit_source("live-s", |s| s.auto = false).unwrap();
        let of_layer = |layer: &str, muted: bool| {
            let mut strip = strip_of(&made, "live-s").unwrap();
            strip.uuid = layer.into();
            strip.layers.clear();
            strip.muted = muted;
            strip
        };
        for (first_on, last_on) in [(true, false), (false, true)] {
            let mut legacy = made.config().clone();
            legacy.live_by_source = false;
            legacy.strips.push(of_layer("a", !first_on));
            legacy.strips.push(of_layer("b", !last_on));
            let mut engine = AudioEngine::new();
            engine.load(legacy);
            let told = engine.adopt_layer_strips(&[("live-s".to_string(), layers(&["a", "b"]), true)]);
            assert_eq!(told, vec!["live-s".to_string()]);
            let scene = vec![("live-s".to_string(), layers(&["a", "b"]), true)];
            let saved = engine.config_for_saving(&scene, &[]);
            for layer in ["a", "b"] {
                let theirs: Vec<&AudioStripConfig> = saved.strips.iter().filter(|s| s.uuid == layer).collect();
                assert_eq!(theirs.len(), 1, "{layer}: one strip for that Nida");
                assert!(theirs[0].muted && !theirs[0].auto, "{layer}: Off there, whichever holds its sink");
            }
        }
        // An NDI source's two, set differently — a level — and one On by
        // hand: Off here, and told; saved, Off there too, though nothing
        // was changed here (that Nida would play the one that is On).
        let mut legacy = made.config().clone();
        legacy.live_by_source = false;
        legacy.strips.push(of_layer("a", false));
        let mut quieter = of_layer("b", true);
        quieter.gain_db = -9.0;
        legacy.strips.push(quieter);
        let mut engine = AudioEngine::new();
        engine.load(legacy);
        let told = engine.adopt_layer_strips(&[("live-s".to_string(), layers(&["a", "b"]), false)]);
        assert_eq!(told, vec!["live-s".to_string()]);
        let scene = vec![("live-s".to_string(), layers(&["a", "b"]), false)];
        let saved = engine.config_for_saving(&scene, &[]);
        for layer in ["a", "b"] {
            let theirs: Vec<&AudioStripConfig> = saved.strips.iter().filter(|s| s.uuid == layer).collect();
            assert_eq!(theirs.len(), 1, "{layer}: one strip for that Nida");
            assert!(theirs[0].muted && !theirs[0].auto, "{layer}: Off there, as it is here");
        }

        // All saying the same, they stand as that Nida had them.
        let mut legacy = made.config().clone();
        legacy.live_by_source = false;
        legacy.strips.push(of_layer("a", false));
        legacy.strips.push(of_layer("b", false));
        let mut engine = AudioEngine::new();
        engine.load(legacy);
        assert!(engine.adopt_layer_strips(&[("live-s".to_string(), layers(&["a", "b"]), true)]).is_empty());
        let scene = vec![("live-s".to_string(), layers(&["a", "b"]), true)];
        let saved = engine.config_for_saving(&scene, &[]);
        for layer in ["a", "b"] {
            let theirs = saved.strips.iter().find(|s| s.uuid == layer).expect("that Nida's own");
            assert!(!theirs.muted && theirs.layers.is_empty(), "{layer}: its own, On as it was");
        }
    }

    /// A show saved in the same batch as a take, before Audio Auto has
    /// looked: a source's strip with Audio Auto is saved as Audio Auto will
    /// have it then — its picture gone from Main, Off; come on Main, On —
    /// not as it was a moment before the take. Inputs the mixer has yet
    /// to see, on Main: On, as Audio Auto will switch them at first sight.
    /// A strip by hand is saved as it is; and so is one whose picture is
    /// where Audio Auto last saw it — switched Off by hand on Main, Off.
    #[test]
    fn a_save_in_the_batch_of_a_take_saves_what_audio_auto_will_make_of_it() {
        let level = |level: f32| -> HashMap<String, f32> { [("live-x".to_string(), level)].into_iter().collect() };
        let scene = |decks: &[&str]| {
            vec![(
                "live-x".to_string(),
                decks.iter().map(|d| (*d).to_string()).collect::<Vec<_>>(),
                false,
            )]
        };
        let saved_on = |engine: &AudioEngine, decks: &[&str], on_air: Option<bool>| {
            // (Told where each strip with Audio Auto looks, as the app does.)
            let on_air: Vec<(String, Option<String>, bool)> = engine
                .auto_follows()
                .into_iter()
                .zip(on_air)
                .map(|((strip, follow), now)| (strip, follow, now))
                .collect();
            let view = SaveView {
                on_air: &on_air,
                ..SaveView::default()
            };
            let saved = engine.config_for_saving_with(&scene(decks), &[], &view);
            !saved.strips.iter().find(|s| s.uuid == "live-x").expect("its strip").muted
        };
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["a", "b"])]);
        engine.set_on_air(level(1.0));
        assert!(!strip_of(&engine, "live-x").unwrap().muted, "on Main with Audio Auto: On");
        // One input removed and Main cut to black, in the batch of the save.
        assert!(!saved_on(&engine, &["b"], Some(false)), "off air at the save: Off");
        assert!(saved_on(&engine, &["b"], Some(true)), "on air still: On");
        assert!(saved_on(&engine, &["b"], None), "(nothing said of where it is: as it is)");
        engine.sync_live(vec![live("live-x", &["b"])]);
        engine.set_on_air(level(0.0));
        assert!(strip_of(&engine, "live-x").unwrap().muted, "as the mixer has it a frame on");
        // Taken to Main and saved in one batch.
        assert!(saved_on(&engine, &["b"], Some(true)), "on air at the save: On");
        // Exchanged for an input the mixer has yet to see, on Main.
        assert!(saved_on(&engine, &["c"], Some(true)), "new inputs on Main: On, at first sight");
        assert!(!saved_on(&engine, &["c"], Some(false)), "new inputs off air: Off");
        // Switched Off by hand on Main: no take since — Off.
        engine.set_on_air(level(1.0));
        engine.edit_source("live-x", |s| s.muted = true).unwrap();
        assert!(!saved_on(&engine, &["b"], Some(true)), "Off by hand on Main");
        // Without Audio Auto: as it is, wherever its picture is.
        engine
            .edit_source("live-x", |s| {
                s.auto = false;
                s.muted = false;
            })
            .unwrap();
        assert!(saved_on(&engine, &["b"], Some(false)), "by hand: On, off air or not");
    }

    /// A show opened that has a running source on another input, with its
    /// own strip for it, and saved before the mixer has looked: what is
    /// saved is the show's strip as its file has it — On, though the
    /// running input is Off, and the other way — which is what the mixer
    /// has a frame later. The scene before staying, the strip the input
    /// had is saved, as the mixer has it then.
    #[test]
    fn a_show_saved_as_it_is_opened_keeps_its_own_strip() {
        for (on_here, on_there) in [(false, true), (true, false)] {
            let opened = || {
                let mut engine = AudioEngine::new();
                engine.sync_live(vec![live("live-x", &["a"])]);
                engine
                    .edit_source("live-x", |s| {
                        s.auto = false;
                        s.muted = !on_here;
                    })
                    .unwrap();
                let mut other = engine.config().clone();
                let theirs = other.strips.iter_mut().find(|s| s.uuid == "live-x").unwrap();
                theirs.muted = !on_there;
                theirs.gain_db = -11.0;
                theirs.layers = vec!["b".to_string()];
                engine.load(other);
                engine
            };
            let saved_as = |engine: &AudioEngine, layer: &str| {
                let saved = engine.config_for_saving(&[("live-x".to_string(), vec![layer.to_string()], false)], &[]);
                let strip = saved.strips.iter().find(|s| s.uuid == "live-x").expect("its strip").clone();
                (!strip.muted, strip.gain_db)
            };
            let mut engine = opened();
            let saved = saved_as(&engine, "b");
            assert_eq!(saved.0, on_there, "the show's own, as its file has it");
            assert!((saved.1 + 11.0).abs() < 1e-6);
            engine.sync_live(vec![live("live-x", &["b"])]);
            let has = strip_of(&engine, "live-x").unwrap();
            assert_eq!((!has.muted, has.gain_db), saved, "as the mixer has it a frame on");

            let mut engine = opened();
            let saved = saved_as(&engine, "a");
            assert_eq!(saved.0, on_here, "the scene before staying: the strip it had");
            assert!(saved.1.abs() < 1e-6);
            engine.sync_live(vec![live("live-x", &["a"])]);
            let has = strip_of(&engine, "live-x").unwrap();
            assert_eq!((!has.muted, has.gain_db), saved, "as the mixer has it a frame on");
        }
    }

    /// A scene put in place of another — a backup brought back whose
    /// settings say nothing of the sound, so that none are loaded: the
    /// inputs that are gone were the scene before's. A card's strip does
    /// not go with its sound to the input the new scene has the card on,
    /// which is new there — it is not the input before, removed.
    #[test]
    fn a_scene_put_in_place_is_not_an_input_removed() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("a", &["a"])]);
        engine
            .edit_source("a", |s| {
                s.auto = false;
                s.muted = false;
                s.gain_db = -3.0;
            })
            .unwrap();
        engine.scene_replaced();
        // (A save before that look writes it so: nothing moved.)
        let handed_on = [("a".to_string(), "b".to_string())];
        let view = SaveView {
            handed: &handed_on,
            ..SaveView::default()
        };
        let saved = engine.config_for_saving_with(&[], &[vec!["b".to_string()]], &view);
        assert!(!saved.strips.iter().any(|s| s.uuid == "b" && !s.is_a_copy()), "saved with no strip moved there");
        let mut handed = live("b", &["b"]);
        handed.was = Some("a".to_string());
        engine.sync_live(vec![handed]);
        let new = strip_of(&engine, "b").expect("a new strip for the scene's input");
        assert!(new.auto && new.muted && new.gain_db.abs() < 1e-6, "new live sound, off till it is on air");
        // (At that look only: handed on within the scene afterwards, the
        // card's strip goes along again.)
        engine.edit_source("b", |s| s.gain_db = -5.0).unwrap();
        let mut handed = live("c", &["c"]);
        handed.was = Some("b".to_string());
        engine.sync_live(vec![handed]);
        assert!((strip_of(&engine, "c").expect("the card's strip").gain_db + 5.0).abs() < 1e-6);
        // (Within the scene, an input removed: its strip goes with the sound.)
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("a", &["a"])]);
        engine.edit_source("a", |s| s.gain_db = -3.0).unwrap();
        let mut handed = live("b", &["b"]);
        handed.was = Some("a".to_string());
        engine.sync_live(vec![handed]);
        assert!((strip_of(&engine, "b").expect("the card's strip").gain_db + 3.0).abs() < 1e-6);
    }

    /// Where a capture card's inputs have more than one strip, the card's
    /// sound is under the one that had it LAST. The mixer notes it at
    /// every look for the layer the sound is under; a strip the sound is
    /// handed away from keeps its older note — nothing is cleared, the
    /// other is newer. A load takes the settings' word: the strip they
    /// mark (it names its own layer), and that stands through looks with
    /// no sound. A save marks the one that had it last, and no strip of a
    /// layer the scene no longer has.
    #[test]
    fn a_cards_sound_is_under_the_strip_that_had_it_last() {
        // A show saved before the mark, a strip under each of two inputs.
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("a", &["a"])]);
        let mut show = engine.config().clone();
        show.live_by_source = true;
        let mut of_b = strip_of(&engine, "a").unwrap();
        of_b.uuid = "b".into();
        show.strips.push(of_b);
        for strip in &mut show.strips {
            strip.layers.clear();
        }
        let mut engine = AudioEngine::new();
        engine.load(show.clone());
        assert!(engine.card_strip_had("a").is_none() && engine.card_strip_had("b").is_none(), "neither says so");
        engine.sync_live(vec![live("b", &["b"])]);
        assert!(engine.card_strip_had("b").is_some() && engine.card_strip_had("a").is_none(), "the one it is under");
        // Handed to the other input, which has a strip of its own: that
        // one had it last now; the one left stays, the older.
        let mut handed = live("a", &["a"]);
        handed.was = Some("b".to_string());
        engine.sync_live(vec![handed]);
        assert!(engine.card_strip_had("a") > engine.card_strip_had("b"), "the newer note goes with the sound");
        assert!(strip_of(&engine, "b").is_some() && engine.card_strip_had("b").is_some(), "the strip left stays");
        // The card silent, looks going by: as it was.
        engine.sync_live(Vec::new());
        engine.sync_live(Vec::new());
        assert!(engine.card_strip_had("a") > engine.card_strip_had("b"));
        // Saved: the one that had it last is marked — and with its layer
        // gone from the scene, neither it nor a mark for it.
        let marks = |saved: &AudioMixConfig| -> Vec<(String, bool)> {
            let mut of: Vec<(String, bool)> = saved
                .strips
                .iter()
                .filter(|s| !s.is_a_copy() && (s.uuid == "a" || s.uuid == "b"))
                .map(|s| (s.uuid.clone(), s.layers.contains(&s.uuid)))
                .collect();
            of.sort();
            of
        };
        let both = [vec!["b".to_string(), "a".to_string()]];
        let saved = engine.config_for_saving_with(&[], &both, &SaveView::default());
        assert_eq!(marks(&saved), [("a".to_string(), true), ("b".to_string(), false)], "last, not first in order");
        let only_b = [vec!["b".to_string()]];
        let saved = engine.config_for_saving_with(&[], &only_b, &SaveView::default());
        assert_eq!(marks(&saved), [("a".to_string(), false), ("b".to_string(), true)], "a strip left says nothing");
        // A show that marked one, opened; the mixer looks before the
        // card's sound has come.
        let mut marked = show;
        marked.strips.iter_mut().find(|s| s.uuid == "b").unwrap().layers = vec!["b".to_string()];
        let mut engine = AudioEngine::new();
        engine.load(marked.clone());
        engine.sync_live(Vec::new());
        engine.sync_live(Vec::new());
        assert!(engine.card_strip_had("b").is_some() && engine.card_strip_had("a").is_none(), "the show's word stands");
        // And over a running show the settings' word is the newest: the
        // card sounding under the other strip, that note is of before.
        let mut engine = AudioEngine::new();
        engine.load(marked.clone());
        engine.sync_live(vec![live("a", &["a"])]);
        assert!(engine.card_strip_had("a").is_some(), "no mark honoured yet: under the one the app gave it");
        engine.reload(marked);
        assert!(engine.card_strip_had("b") > engine.card_strip_had("a"), "the settings' word, the newest");
    }

    /// A scene put in place with NO settings loaded (a backup from before
    /// the mixer was saved, brought back): an input that goes with it is
    /// remembered as it was, as one removed is — Off by hand here, though
    /// the settings loaded earlier said On for it. Back under its id in
    /// the scene put in place next, it is Off.
    #[test]
    fn an_input_gone_with_a_scene_put_in_place_is_remembered_as_it_was() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["a"])]);
        engine
            .edit_source("live-x", |s| {
                s.auto = false;
                s.muted = false;
            })
            .unwrap();
        let saved = engine.config_for_saving(&[("live-x".to_string(), vec!["a".to_string()], false)], &[]);
        engine.reload(saved);
        engine.sync_live(vec![live("live-x", &["a"])]);
        assert!(!strip_of(&engine, "live-x").unwrap().muted, "On, as the show says");
        engine.edit_source("live-x", |s| s.muted = true).unwrap();
        engine.scene_replaced();
        engine.sync_live(Vec::new());
        engine.scene_replaced();
        engine.sync_live(vec![live("live-x", &["a"])]);
        assert!(strip_of(&engine, "live-x").unwrap().muted, "as it was when it went: Off");
    }

    /// An older Nida's settings loaded with NO scene beside them: nothing
    /// is looked over, the layers running are the show's, and the strip
    /// under the running layer's id is that input's — On, as the file
    /// says, though the input is Off now. Not at the load itself (a scene
    /// that came might have the source on other layers too, saying Off);
    /// at the mixer's look. A save before that look writes On.
    #[test]
    fn an_older_files_strip_of_the_very_input_is_so_at_the_look_where_no_scene_comes() {
        let mut engine = AudioEngine::new();
        // (With a feed: what the mixing thread plays it by is read there.)
        let (_tx, rx) = crossbeam_channel::unbounded();
        let mut with_a_feed = live("live-x", &["a"]);
        with_a_feed.feed = Some(LiveFeed {
            rx,
            rate: 48_000,
            channels: 2,
        });
        engine.sync_live(vec![with_a_feed]);
        let heard_on = |engine: &AudioEngine| {
            let core = engine.core.lock().unwrap();
            !core.sources.iter().find(|s| s.uuid == "live-x").expect("its sound").muted
        };
        engine.edit_source("live-x", |s| s.auto = false).unwrap();
        assert!(strip_of(&engine, "live-x").unwrap().muted, "Off now");
        let mut legacy = engine.config().clone();
        legacy.live_by_source = false;
        let mut of_a = strip_of(&engine, "live-x").unwrap();
        of_a.uuid = "a".into();
        of_a.layers.clear();
        of_a.muted = false;
        legacy.strips.retain(|s| s.uuid != "live-x");
        legacy.strips.push(of_a);
        engine.reload(legacy);
        assert!(strip_of(&engine, "live-x").unwrap().muted, "not On at the load itself");
        let saved = engine.config_for_saving(&[("live-x".to_string(), vec!["a".to_string()], false)], &[]);
        assert!(!saved.strips.iter().find(|s| s.uuid == "live-x").unwrap().muted, "saved as the file says: On");
        // (Till that look the strip takes no command: one taken would be
        // undone by it.)
        engine.note_inputs_now(&[("live-x".to_string(), vec!["a".to_string()])]);
        assert!(
            matches!(engine.edit_source("live-x", |s| s.muted = true), Err(AudioMixError::InputsChanged(_))),
            "a mute before the look is refused"
        );
        assert!(!heard_on(&engine), "nor heard On");
        engine.sync_live(vec![live("live-x", &["a"])]);
        assert!(!strip_of(&engine, "live-x").unwrap().muted, "the mixer's look: On, as the file says of this input");
        assert!(heard_on(&engine), "and heard so: the mixing thread is told at that look");
        engine.note_inputs_now(&[("live-x".to_string(), vec!["a".to_string()])]);
        engine.edit_source("live-x", |s| s.muted = true).expect("and takes commands again");
    }

    /// A save never takes a strip from under a capture card's input. Three
    /// inputs that are one card as far as can be seen — two with strips,
    /// one On by hand and one Off — may be two cards, one of them
    /// unplugged and its input bound to the other by name: each strip
    /// stays as it is, sounding or not, and only the input that has none
    /// gets a copy — of the strip the card sounds under, for an older
    /// Nida.
    #[test]
    fn a_save_keeps_every_strip_under_a_cards_inputs() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("seed", &["seed"])]);
        for (layer, on) in [("a", true), ("b", false)] {
            let mut strip = strip_of(&engine, "seed").unwrap();
            strip.uuid = layer.into();
            strip.layers = vec![layer.to_string()];
            strip.auto = false;
            strip.muted = !on;
            engine.config.strips.push(strip);
        }
        let one_card = vec![vec!["a".to_string(), "b".to_string(), "c".to_string()]];
        for sounding_under in [None, Some("a"), Some("b")] {
            let mut sounds = vec![live("seed", &["seed"])];
            sounds.extend(sounding_under.map(|layer| live(layer, &[layer])));
            engine.sync_live(sounds);
            let saved = engine.config_for_saving(&[], &one_card);
            let of = |layer: &str| saved.strips.iter().find(|s| s.uuid == layer).expect("a strip").clone();
            assert!(!of("a").muted && !of("a").is_a_copy(), "its own, On (sounding under {sounding_under:?})");
            assert!(of("b").muted && !of("b").is_a_copy(), "its own, Off (sounding under {sounding_under:?})");
            let copy = of("c");
            assert!(copy.is_a_copy(), "the input without a strip: a copy");
            assert_eq!(!copy.muted, sounding_under != Some("b"), "of the strip the card sounds under, else the first");
            // And the file says which of the two has the card's sound: that
            // strip names its own layer, the other none.
            let has_it = sounding_under.unwrap_or("a");
            for layer in ["a", "b"] {
                assert_eq!(of(layer).layers.contains(&layer.to_string()), layer == has_it, "{layer} marked");
            }
            // Opened cold, the show gives the card's sound to that one.
            let mut cold = AudioEngine::new();
            cold.load(saved.clone());
            for layer in ["a", "b"] {
                assert_eq!(cold.card_strip_had(layer).is_some(), layer == has_it, "{layer}: the card's, to the show opened");
            }
        }
    }

    /// A capture card's strip carried over the show's own settings loaded
    /// again, the show having the card's strip under another input: the
    /// look hands the card's sound to that input and the carried strip
    /// goes — and a save before the look does not write it.
    #[test]
    fn a_carried_card_strip_whose_sound_is_handed_on_is_not_saved() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("a", &["a"])]);
        engine
            .edit_source("a", |s| {
                s.auto = false;
                s.muted = false;
            })
            .unwrap();
        // The show's own settings: the card's strip under b, Off.
        let mut ours = engine.config().clone();
        let strip = ours.strips.iter_mut().find(|s| s.uuid == "a").unwrap();
        strip.uuid = "b".into();
        strip.layers = vec!["b".to_string()];
        strip.muted = true;
        engine.reload(ours);
        assert!(strip_of(&engine, "a").is_some(), "carried: nothing said of that layer");
        let card = vec![vec!["a".to_string(), "b".to_string()]];
        let to_b = [("a".to_string(), "b".to_string())];
        let view = SaveView {
            handed: &to_b,
            ..SaveView::default()
        };
        let saved = engine.config_for_saving_with(&[], &card, &view);
        let own: Vec<(&str, bool)> = saved
            .strips
            .iter()
            .filter(|s| ["a", "b"].contains(&s.uuid.as_str()) && !s.is_a_copy())
            .map(|s| (s.uuid.as_str(), s.muted))
            .collect();
        assert_eq!(own, vec![("b", true)], "the show's strip alone, Off");
        let mut handed = live("b", &["b"]);
        handed.was = Some("a".to_string());
        engine.sync_live(vec![handed]);
        assert!(strip_of(&engine, "a").is_none() && strip_of(&engine, "b").is_some_and(|s| s.muted));
    }

    /// A card's sound handed from one of its inputs to another (the show
    /// has the card's strip under the other): the same sound goes on — the
    /// mixing thread's source with its feed is the other strip's, nothing
    /// is started anew — under that strip's settings.
    #[test]
    fn a_sound_handed_to_another_strip_goes_on_without_a_break() {
        let mut engine = AudioEngine::new();
        let (tx, rx) = crossbeam_channel::unbounded::<crate::audio::PcmChunk>();
        let mut sound = live("a", &["a"]);
        sound.feed = Some(LiveFeed {
            rx,
            rate: 48_000,
            channels: 2,
        });
        engine.sync_live(vec![sound]);
        engine
            .edit_source("a", |s| {
                s.auto = false;
                s.muted = false;
                s.gain_db = -3.0;
            })
            .unwrap();
        engine.set_solo("a", true).unwrap();
        // The show's strip for the card, under its other input.
        let mut the_shows = strip_of(&engine, "a").unwrap();
        the_shows.uuid = "b".into();
        the_shows.layers = vec!["b".to_string()];
        the_shows.gain_db = -9.0;
        engine.config.strips.push(the_shows);
        let mut handed = live("b", &["b"]);
        handed.was = Some("a".to_string());
        engine.sync_live(vec![handed]);
        assert_eq!(engine.live_key("b"), Some(7), "its sound under the other strip");
        assert!(engine.live_key("a").is_none());
        {
            let core = engine.core.lock().unwrap();
            let sources: Vec<(&str, f32, bool)> =
                core.sources.iter().map(|s| (s.uuid.as_str(), s.gain_db, s.muted)).collect();
            assert_eq!(sources, vec![("b", -9.0, false)], "the same source, by the other strip's settings");
        }
        assert!(tx.send(crate::audio::PcmChunk { samples: vec![0.0; 4], lost_before: 0 }).is_ok(), "its feed is kept");
        assert!(!engine.solos.contains("a") && !engine.solos.contains("b"), "the solo was the other strip's");
        // (A sound of another key is not the same sound: nothing is moved.)
        let mut another = live("c", &["c"]);
        another.key = 8;
        another.was = Some("b".to_string());
        engine.sync_live(vec![live("b", &["b"]), another]);
        assert_eq!(engine.live_key("b"), Some(7), "left where it is");
    }

    /// A sound handed to a strip that another sound was under (another
    /// card's, on that input till now): that one goes, and this one is the
    /// strip's — its own feed kept, the other's let go; the strip never
    /// left with the other's sound under this one's key. Two cards that
    /// change places are both handed over, each feed kept. And a sound
    /// handed to an input that has no strip takes its strip along, as it
    /// is set and soloed — the input that had it removed, the card is
    /// heard on as it was.
    #[test]
    fn a_sound_handed_over_takes_the_place_it_is_given() {
        let chunk = || crate::audio::PcmChunk {
            samples: vec![0.0; 4],
            lost_before: 0,
        };
        let with_feed = |uuid: &str, key: u64| {
            let (tx, rx) = crossbeam_channel::unbounded::<crate::audio::PcmChunk>();
            let mut sound = live(uuid, &[uuid]);
            sound.key = key;
            sound.feed = Some(LiveFeed {
                rx,
                rate: 48_000,
                channels: 2,
            });
            (sound, tx)
        };
        let handed = |to: &str, from: &str, key: u64| {
            let mut sound = live(to, &[to]);
            sound.key = key;
            sound.was = Some(from.to_string());
            sound
        };
        let two_cards = || {
            let mut engine = AudioEngine::new();
            let (x, of_x) = with_feed("a", 7);
            let (y, of_y) = with_feed("b", 9);
            engine.sync_live(vec![x, y]);
            engine.edit_source("a", |s| s.gain_db = -3.0).unwrap();
            engine.edit_source("b", |s| s.gain_db = -9.0).unwrap();
            (engine, of_x, of_y)
        };
        let on_the_thread = |engine: &AudioEngine| {
            let core = engine.core.lock().unwrap();
            let mut sources: Vec<(String, f32)> = core.sources.iter().map(|s| (s.uuid.clone(), s.gain_db)).collect();
            sources.sort_by(|one, other| one.0.cmp(&other.0));
            sources
        };

        // X's sound to the input Y's was on, Y gone from the show.
        let (mut engine, of_x, of_y) = two_cards();
        engine.sync_live(vec![handed("b", "a", 7)]);
        assert_eq!(engine.live_key("b"), Some(7), "X's sound under b");
        assert!(engine.live_key("a").is_none());
        assert_eq!(on_the_thread(&engine), vec![("b".to_string(), -9.0)], "one source, by b's strip");
        assert!(of_x.send(chunk()).is_ok(), "X's feed kept");
        assert!(of_y.send(chunk()).is_err(), "Y's let go");

        // The two change places.
        let (mut engine, of_x, of_y) = two_cards();
        engine.sync_live(vec![handed("b", "a", 7), handed("a", "b", 9)]);
        assert_eq!((engine.live_key("a"), engine.live_key("b")), (Some(9), Some(7)));
        assert_eq!(on_the_thread(&engine), vec![("a".to_string(), -3.0), ("b".to_string(), -9.0)]);
        assert!(of_x.send(chunk()).is_ok() && of_y.send(chunk()).is_ok(), "both feeds kept");

        // To an input that has no strip: the strip goes with the sound.
        let mut engine = AudioEngine::new();
        let (x, of_x) = with_feed("a", 7);
        engine.sync_live(vec![x]);
        engine
            .edit_source("a", |s| {
                s.auto = false;
                s.muted = false;
                s.gain_db = -3.0;
            })
            .unwrap();
        engine.set_solo("a", true).unwrap();
        engine.sync_live(vec![handed("c", "a", 7)]);
        let its = strip_of(&engine, "c").expect("the card's strip, under the input that has its sound");
        assert!(!its.muted && !its.auto && (its.gain_db + 3.0).abs() < 1e-6, "as it was set");
        assert_eq!(its.layers, vec!["c".to_string()]);
        assert!(strip_of(&engine, "a").is_none(), "one strip for the card");
        assert!(engine.solos.contains("c") && !engine.solos.contains("a"), "its solo with it");
        assert_eq!(on_the_thread(&engine), vec![("c".to_string(), -3.0)]);
        assert!(of_x.send(chunk()).is_ok(), "its feed kept");

        // A save before that look writes the same: the strip under the
        // input its sound goes to.
        let on_a = || {
            let mut engine = AudioEngine::new();
            let (x, of_x) = with_feed("a", 7);
            engine.sync_live(vec![x]);
            engine
                .edit_source("a", |s| {
                    s.auto = false;
                    s.muted = false;
                    s.gain_db = -3.0;
                })
                .unwrap();
            (engine, of_x)
        };
        let (engine, _of_x) = on_a();
        let to_c = [("a".to_string(), "c".to_string())];
        let view = SaveView {
            handed: &to_c,
            ..SaveView::default()
        };
        let saved = engine.config_for_saving_with(&[], &[vec!["c".to_string()]], &view);
        let its = saved.strips.iter().find(|s| s.uuid == "c").expect("saved under the input it goes to");
        assert!(!its.muted && (its.gain_db + 3.0).abs() < 1e-6, "as it is set");
        assert!(!saved.strips.iter().any(|s| s.uuid == "a"), "and not under the one that is gone");

        // After settings were loaded, the strip under that id is the
        // show's — one it kept of an input it no longer has — not the one
        // the sound was heard by: it does not go along. The input the
        // sound comes to is new to that show; and so it is saved.
        let (mut engine, _of_x) = on_a();
        engine.load(engine.config().clone());
        let saved = engine.config_for_saving_with(&[], &[vec!["c".to_string()]], &view);
        assert!(saved.strips.iter().any(|s| s.uuid == "a") && !saved.strips.iter().any(|s| s.uuid == "c"));
        engine.sync_live(vec![handed("c", "a", 7)]);
        assert!(strip_of(&engine, "a").is_some_and(|s| !s.muted), "the show's strip stays where it is");
        let new = strip_of(&engine, "c").expect("a new strip");
        assert!(new.auto && new.gain_db.abs() < 1e-6, "new live sound to that show");

        // What Audio Auto has seen goes with the strip: switched Off by
        // hand on air, the card is not taken for newly on air under the
        // input its sound is handed to.
        let mut engine = AudioEngine::new();
        let (x, _of_x) = with_feed("a", 7);
        engine.sync_live(vec![x]);
        let on_air = |uuid: &str| -> HashMap<String, f32> { [(uuid.to_string(), 1.0)].into_iter().collect() };
        engine.set_on_air(on_air("a"));
        assert!(!strip_of(&engine, "a").unwrap().muted, "on air with Audio Auto: On");
        engine.edit_source("a", |s| s.muted = true).unwrap();
        engine.sync_live(vec![handed("c", "a", 7)]);
        engine.set_on_air(on_air("c"));
        assert!(strip_of(&engine, "c").unwrap().muted, "Off by hand on air: stays Off");
    }

    /// A capture card's strip with Audio Auto is saved as Audio Auto will
    /// have it at its next look, like a source's: on Main and taken off in
    /// the batch of the save — Off. Its sound handed to another input in
    /// that batch, the strip going with it: by that input's picture, and
    /// by what Audio Auto had seen of the card — off air, now on Main: On;
    /// switched Off by hand on air, and on air still: Off.
    #[test]
    fn a_cards_audio_auto_is_forecast_in_a_save_too() {
        let level = |uuid: &str, level: f32| -> HashMap<String, f32> { [(uuid.to_string(), level)].into_iter().collect() };
        let saved_on = |engine: &AudioEngine, layer: &str, handed: &[(String, String)], now: bool| {
            let follow = engine.auto_follows().into_iter().next().expect("where its strip looks").1;
            let on_air = [(layer.to_string(), follow, now)];
            let view = SaveView {
                on_air: &on_air,
                handed,
                ..SaveView::default()
            };
            let saved = engine.config_for_saving_with(&[], &[vec![layer.to_string()]], &view);
            !saved.strips.iter().find(|s| s.uuid == layer).expect("the card's strip").muted
        };
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("a", &["a"])]);
        engine.set_on_air(level("a", 1.0));
        assert!(!strip_of(&engine, "a").unwrap().muted, "on Main with Audio Auto: On");
        assert!(!saved_on(&engine, "a", &[], false), "taken off Main in the batch of the save: Off");
        assert!(saved_on(&engine, "a", &[], true), "on Main still: On");

        let to_c = [("a".to_string(), "c".to_string())];
        engine.set_on_air(level("a", 0.0));
        assert!(strip_of(&engine, "a").unwrap().muted, "off air: Off");
        assert!(saved_on(&engine, "c", &to_c, true), "handed to an input on Main: On");
        assert!(!saved_on(&engine, "c", &to_c, false), "handed to an input off air: Off");
        engine.set_on_air(level("a", 1.0));
        engine.edit_source("a", |s| s.muted = true).unwrap();
        assert!(!saved_on(&engine, "c", &to_c, true), "Off by hand on air, on air still: Off");
    }

    /// A capture card's strip carried over the show's own settings loaded
    /// again — they say nothing of the card — is its layer's own, and saved
    /// with the show: a save before the mixer has looked does not leave it
    /// out. Unless the scene no longer has that layer: then the look drops
    /// it, and so does the save.
    #[test]
    fn a_cards_carried_strip_is_saved() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("cam-layer", &["cam-layer"])]);
        engine.edit_source("cam-layer", |s| s.gain_db = -6.0).unwrap();
        let mut loaded = engine.config().clone();
        loaded.strips.clear();
        engine.reload(loaded);
        let saved = engine.config_for_saving(&[], &[vec!["cam-layer".to_string()]]);
        let of_it = saved.strips.iter().find(|s| s.uuid == "cam-layer").expect("the card's strip");
        assert!((of_it.gain_db + 6.0).abs() < 1e-6, "as it is: {}", of_it.gain_db);
        let without_it = engine.config_for_saving(&[], &[]);
        assert!(!without_it.strips.iter().any(|s| s.uuid == "cam-layer"), "its layer gone from the scene");
        engine.sync_live(Vec::new());
        assert!(strip_of(&engine, "cam-layer").is_none(), "as the mixer has it after the look");
    }

    /// The show's own settings loaded again, saying nothing of a running
    /// source, the scene having it on another input — and saved before the
    /// mixer has looked: the strip carried is the input's before, and goes
    /// when the mixer looks. It is not saved: the source is new, and saved
    /// as the show starts new live sound — nothing said of it, or, in a
    /// show where new live sound starts off, its off strip. Still on the
    /// input it had, the strip is the source's, and saved. Another show's
    /// settings carry nothing: new live sound, whatever the input.
    #[test]
    fn a_carried_strip_that_goes_is_not_saved_as_the_shows() {
        for starts_off in [false, true] {
            let mut engine = AudioEngine::new();
            engine.sync_live(vec![live("live-x", &["a"])]);
            engine
                .edit_source("live-x", |s| {
                    s.auto = false;
                    s.gain_db = -7.0;
                })
                .unwrap();
            let mut opened = engine.config().clone();
            opened.strips.clear();
            opened.live_starts_off = starts_off;
            engine.reload(opened);
            let on_another = [("live-x".to_string(), vec!["b".to_string()], false)];
            let saved = engine.config_for_saving(&on_another, &[]);
            let of_it = saved.strips.iter().find(|s| s.uuid == "live-x");
            if starts_off {
                let of_it = of_it.expect("what the show says of new live sound");
                assert!(of_it.muted && !of_it.auto && of_it.gain_db.abs() < 1e-6, "new: off, at unity");
            } else {
                assert!(of_it.is_none(), "nothing said of it: {of_it:?}");
            }
            engine.sync_live(vec![live("live-x", &["b"])]);
            let has = strip_of(&engine, "live-x").expect("a new strip");
            assert!(has.gain_db.abs() < 1e-6, "as the mixer has it then: new");
            assert_eq!(has.auto, !starts_off);

            let mut engine = AudioEngine::new();
            engine.sync_live(vec![live("live-x", &["a"])]);
            engine.edit_source("live-x", |s| s.gain_db = -7.0).unwrap();
            let mut opened = engine.config().clone();
            opened.strips.clear();
            opened.live_starts_off = starts_off;
            engine.reload(opened.clone());
            let on_its_own = [("live-x".to_string(), vec!["a".to_string()], false)];
            let saved = engine.config_for_saving(&on_its_own, &[]);
            let of_it = saved.strips.iter().find(|s| s.uuid == "live-x").expect("the source's");
            assert!((of_it.gain_db + 7.0).abs() < 1e-6, "as it is: {}", of_it.gain_db);

            // Another show's settings, the very same input in it: new live
            // sound to that show — saved as such, and so the mixer has it.
            let mut engine = AudioEngine::new();
            engine.sync_live(vec![live("live-x", &["a"])]);
            engine.edit_source("live-x", |s| s.gain_db = -7.0).unwrap();
            engine.load(opened);
            let saved = engine.config_for_saving(&on_its_own, &[]);
            let of_it = saved.strips.iter().find(|s| s.uuid == "live-x");
            assert_eq!(of_it.is_some(), starts_off, "said only by a show that starts live sound off");
            assert!(of_it.is_none_or(|s| s.gain_db.abs() < 1e-6 && s.muted && !s.auto));
            engine.sync_live(vec![live("live-x", &["a"])]);
            let has = strip_of(&engine, "live-x").expect("a new strip");
            assert!(has.gain_db.abs() < 1e-6 && has.muted, "new, as it was saved");
            assert_eq!(has.auto, !starts_off);
        }
    }

    /// An older Nida's show with an NDI source on three inputs, their
    /// strips alike and by hand: two On, one Off. That Nida, a receiver to
    /// each input, played the source twice. Opened here it is On, once;
    /// saved, its strips for that Nida do not stand as they were: one On,
    /// the others Off — heard once there too. One On alone, they stand.
    #[test]
    fn two_strips_on_by_hand_in_an_older_show_are_saved_to_play_once() {
        let layers = |of: &[&str]| of.iter().map(|l| (*l).to_string()).collect::<Vec<_>>();
        let mut made = AudioEngine::new();
        made.sync_live(vec![live("live-x", &["a", "b", "c"])]);
        made.edit_source("live-x", |s| s.auto = false).unwrap();
        let of_layer = |layer: &str, on: bool| {
            let mut strip = strip_of(&made, "live-x").unwrap();
            strip.uuid = layer.into();
            strip.layers.clear();
            strip.muted = !on;
            strip
        };
        for (on, heard) in [([true, true, false], "twice"), ([false, true, false], "once")] {
            let mut legacy = made.config().clone();
            legacy.live_by_source = false;
            for (layer, on) in ["a", "b", "c"].into_iter().zip(on) {
                legacy.strips.push(of_layer(layer, on));
            }
            let mut engine = AudioEngine::new();
            engine.load(legacy);
            let scene = [("live-x".to_string(), layers(&["a", "b", "c"]), false)];
            assert!(engine.adopt_layer_strips(&scene).is_empty(), "alike: untold");
            assert!(!strip_of(&engine, "live-x").unwrap().muted, "On here");
            let saved = engine.config_for_saving(&scene, &[]);
            let on_there: Vec<bool> = ["a", "b", "c"]
                .iter()
                .map(|layer| {
                    let theirs: Vec<&AudioStripConfig> = saved.strips.iter().filter(|s| s.uuid == *layer).collect();
                    assert_eq!(theirs.len(), 1, "{layer}: one strip for that Nida");
                    !theirs[0].muted
                })
                .collect();
            assert_eq!(on_there.iter().filter(|on| **on).count(), 1, "heard {heard} there before: once now");
            if heard == "once" {
                assert_eq!(on_there, on.to_vec(), "its own strips stand");
            }
        }
    }

    /// A show saved in the same batch in which a source's input is
    /// exchanged for one the mixer has yet to see: saved as the mixer will
    /// have the strip when it looks — as remembered for that input — and a
    /// command that came in between, refused, changes neither.
    #[test]
    fn a_save_in_the_batch_of_an_exchange_saves_what_the_mixer_will_have() {
        for on in [false, true] {
            let mut engine = AudioEngine::new();
            engine.sync_live(vec![live("live-x", &["a", "b"])]);
            engine
                .edit_source("live-x", |s| {
                    s.auto = false;
                    s.muted = !on;
                })
                .unwrap();
            // b goes, remembered as the strip is then; the strip switched
            // the other way for a.
            engine.sync_live(vec![live("live-x", &["a"])]);
            engine.edit_source("live-x", |s| s.muted = on).unwrap();
            // One batch: b back, a removed, a command, the save.
            let now = vec![("live-x".to_string(), vec!["b".to_string()])];
            engine.note_inputs_now(&now);
            assert!(engine.edit_source("live-x", |s| s.muted = on).is_err(), "refused");
            let saved = engine.config_for_saving(&[("live-x".to_string(), vec!["b".to_string()], false)], &[]);
            let saved_on = !saved.strips.iter().find(|s| s.uuid == "live-x").unwrap().muted;
            assert_eq!(saved_on, on, "saved as remembered for b");
            engine.sync_live(vec![live("live-x", &["b"])]);
            assert_eq!(!strip_of(&engine, "live-x").unwrap().muted, on, "as the mixer has it then");
        }
    }

    /// A show this Nida saved, opened and saved again by one from before
    /// strips were the sources' own, and opened here once more. That Nida
    /// changed its layers' strips and carried the sources' along unread,
    /// the mark gone: its layers' strips are the show's word, the sources'
    /// old ones are not.
    #[test]
    fn a_show_an_older_nida_saved_again_is_read_by_its_layers_strips() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["a"])]);
        engine
            .edit_source("live-x", |s| {
                s.auto = false;
                s.muted = false;
                s.gain_db = -2.0;
            })
            .unwrap();
        let mut saved = engine.config_for_saving(&[("live-x".to_string(), vec!["a".to_string()], false)], &[]);
        // The older Nida: the mark dropped with every field it does not
        // know, the layer's strip switched Off and pulled down there.
        saved.live_by_source = false;
        for strip in &mut saved.strips {
            strip.layers.clear();
        }
        let theirs = saved.strips.iter_mut().find(|s| s.uuid == "a").expect("the layer's");
        theirs.muted = true;
        theirs.gain_db = -11.0;
        let mut engine = AudioEngine::new();
        engine.load(saved);
        assert!(strip_of(&engine, "live-x").is_none(), "the source's old strip is not the show's word");
        engine.adopt_layer_strips(&[("live-x".to_string(), vec!["a".to_string()], false)]);
        engine.sync_live(vec![live("live-x", &["a"])]);
        let strip = strip_of(&engine, "live-x").expect("from its layer's");
        assert!(strip.muted && (strip.gain_db + 11.0).abs() < 1e-6, "as that Nida left its layer");
    }

    /// An older Nida's show opened over a running one. The show opened has
    /// a strip left for the layer running (an input it had once) and the
    /// source on a layer of its own: the running input is as that strip
    /// says till the scene is looked over, and then the show's own layer's
    /// strip is the source's — not skipped for the one taken at the load.
    /// With both layers in the show, set differently: looked over
    /// together, Off, and told.
    #[test]
    fn an_older_shows_own_layer_comes_before_the_strip_taken_at_the_load() {
        for both in [false, true] {
            let mut engine = AudioEngine::new();
            engine.sync_live(vec![live("live-x", &["a"])]);
            engine.edit_source("live-x", |s| s.auto = false).unwrap();
            let of_layer = |engine: &AudioEngine, layer: &str, muted: bool| {
                let mut strip = strip_of(engine, "live-x").unwrap();
                strip.uuid = layer.into();
                strip.layers.clear();
                strip.muted = muted;
                strip
            };
            let mut legacy = engine.config().clone();
            legacy.live_by_source = false;
            let mut of_a = of_layer(&engine, "a", true);
            // (In the show that keeps both: set differently — one with
            // Audio Auto, one On by hand.)
            of_a.auto = both;
            legacy.strips.push(of_a);
            legacy.strips.push(of_layer(&engine, "b", false));
            engine.edit_source("live-x", |s| s.muted = false).unwrap();
            engine.load(legacy);
            assert!(strip_of(&engine, "live-x").unwrap().muted, "the running layer's, at the load");
            let in_the_show: Vec<String> = if both {
                vec!["a".to_string(), "b".to_string()]
            } else {
                vec!["b".to_string()]
            };
            let differing = engine.adopt_layer_strips(&[("live-x".to_string(), in_the_show.clone(), false)]);
            let shown: Vec<&str> = in_the_show.iter().map(String::as_str).collect();
            engine.sync_live(vec![live("live-x", &shown)]);
            let strip = strip_of(&engine, "live-x").unwrap();
            if both {
                assert_eq!(differing, vec!["live-x".to_string()], "set differently: told");
                assert!(strip.muted && !strip.auto, "and Off, without Audio Auto");
            } else {
                assert!(differing.is_empty());
                assert!(!strip.muted, "On, as the show has its own layer");
            }
            assert_eq!(engine.config().strips.iter().filter(|s| s.uuid == "live-x").count(), 1);
        }
    }

    /// A strip a running source carried over its own show's settings
    /// loaded again — the show saved nothing of that source — is not the
    /// show's word for ANOTHER input of it: the show loaded has the source
    /// on a layer of its own (the input was replaced since), and that layer
    /// is new to the strip. Off. The very input it was On with still
    /// there, it stays On. Another show opened — a copy, saved before the
    /// source's first sound, the very same input in it — has no word for
    /// the source at all: new live sound there, as when it is opened cold.
    #[test]
    fn a_carried_strip_is_not_the_shows_word_for_another_input() {
        for (in_the_show, opened) in [("a", false), ("b", false), ("a", true), ("b", true)] {
            let mut engine = AudioEngine::new();
            engine.sync_live(vec![live("live-x", &["b"])]);
            engine
                .edit_source("live-x", |s| {
                    s.auto = false;
                    s.muted = false;
                })
                .unwrap();
            let mut saved = engine.config().clone();
            saved.strips.clear();
            if opened {
                engine.load(saved);
                assert!(strip_of(&engine, "live-x").is_none(), "another show has no word for it");
            } else {
                engine.reload(saved);
                assert!(!strip_of(&engine, "live-x").expect("carried").muted, "as it was, at the load");
            }
            engine.sync_live(vec![live("live-x", &[in_the_show])]);
            let strip = strip_of(&engine, "live-x").expect("a strip");
            let stays_on = !opened && in_the_show == "b";
            assert_eq!(!strip.muted, stays_on, "shown by {in_the_show} in the show loaded (opened: {opened})");
            assert_eq!(strip.auto, !stays_on, "a new strip, with Audio Auto — but for the one that stays");
            assert_eq!(strip.layers, vec![in_the_show.to_string()]);
        }
    }

    /// A steady level as a live source's sound, sent till the closure given
    /// back is called.
    fn steady(level: f32) -> (crossbeam_channel::Receiver<crate::audio::PcmChunk>, impl FnOnce()) {
        let (tx, rx) = crossbeam_channel::unbounded();
        let sending = Arc::new(AtomicBool::new(true));
        let going = sending.clone();
        let sender = std::thread::spawn(move || {
            let frame = vec![level; 2 * 1470];
            while going.load(Ordering::Relaxed) {
                let _ = tx.send(crate::audio::PcmChunk {
                    samples: frame.clone(),
                    lost_before: 0,
                });
                std::thread::sleep(Duration::from_micros(33_333));
            }
        });
        (rx, move || {
            sending.store(false, Ordering::Relaxed);
            let _ = sender.join();
        })
    }

    /// What the settings loaded say of a running input is so at once, with
    /// the buses round it — there is no moment in which a Master they open
    /// finds the source as it was: Off there, it is Off; sent nowhere
    /// there, sent nowhere.
    #[test]
    fn what_the_settings_loaded_say_of_a_running_input_is_so_at_once() {
        for sent_nowhere in [false, true] {
            let mut engine = AudioEngine::new();
            let master = engine.default_bus().expect("Master").to_string();
            let (rx, stop) = steady(0.5);
            let mut running = live("live-x", &["d1"]);
            running.feed = Some(LiveFeed {
                rx,
                rate: 44_100,
                channels: 2,
            });
            engine.sync_live(vec![running]);
            engine
                .edit_source("live-x", |s| {
                    s.auto = false;
                    s.muted = false;
                })
                .unwrap();
            let before = loudest(&engine, &master, 0.4);
            let mut loaded = engine.config().clone();
            let strip = loaded.strips.iter_mut().find(|s| s.uuid == "live-x").unwrap();
            if sent_nowhere {
                strip.sends.clear();
            } else {
                strip.muted = true;
            }
            engine.load(loaded);
            std::thread::sleep(Duration::from_millis(200));
            let waiting = loudest(&engine, &master, 0.3);
            stop();
            assert!(before > 0.3, "heard: peak {before}");
            assert!(waiting < 1e-4, "quiet at once (sent nowhere: {sent_nowhere}): peak {waiting}");
        }
    }

    /// A show opened while a source is half way through a fade out, its
    /// settings saying nothing of that source: the sound stays at the level
    /// the fade has it at — the strip it has goes on with it — and does not
    /// jump to full for the moment a source without a strip would.
    #[test]
    fn a_fade_is_not_forgotten_when_a_show_is_opened() {
        let mut engine = AudioEngine::new();
        let master = engine.default_bus().expect("Master").to_string();
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut running = live("live-x", &["d1"]);
        running.feed = Some(LiveFeed {
            rx,
            rate: 44_100,
            channels: 2,
        });
        engine.sync_live(vec![running]);
        let sending = Arc::new(AtomicBool::new(true));
        let sender = {
            let sending = sending.clone();
            std::thread::spawn(move || {
                let frame = vec![0.5_f32; 2 * 1470];
                while sending.load(Ordering::Relaxed) {
                    let _ = tx.send(crate::audio::PcmChunk {
                        samples: frame.clone(),
                        lost_before: 0,
                    });
                    std::thread::sleep(Duration::from_micros(33_333));
                }
            })
        };
        let at = |level: f32| -> HashMap<String, f32> {
            [("live-x".to_string(), level)].into_iter().collect()
        };
        engine.set_on_air(at(1.0));
        let whole = loudest(&engine, &master, 0.4);
        engine.set_on_air(at(0.25));
        std::thread::sleep(Duration::from_millis(200));
        let fading = loudest(&engine, &master, 0.3);
        let mut other = engine.config().clone();
        other.strips.clear();
        engine.load(other);
        std::thread::sleep(Duration::from_millis(200));
        let waiting = loudest(&engine, &master, 0.3);
        sending.store(false, Ordering::Relaxed);
        let _ = sender.join();
        assert!(whole > 0.3, "on air: peak {whole}");
        assert!(fading < whole * 0.6, "three quarters down the fade: peak {fading} of {whole}");
        assert!(waiting < whole * 0.6, "and no louder while the show opens: peak {waiting}");
    }

    /// Another show opened resets nothing that runs, as it never did: a
    /// copy of the show (Save As) has the same inputs, and they play on —
    /// their sound, a solo, and what Audio Auto knows of them, so a strip
    /// switched Off by hand on air stays Off. A capture card's, which is
    /// its layer's, and an NDI source's, which is the source's, alike.
    #[test]
    fn another_show_opened_resets_nothing_that_runs() {
        let mut engine = AudioEngine::new();
        let both = || vec![live("cam-layer", &["cam-layer"]), live("live-x", &["d1"])];
        let on_air = || -> HashMap<String, f32> {
            [("cam-layer".to_string(), 1.0), ("live-x".to_string(), 1.0)]
                .into_iter()
                .collect()
        };
        engine.sync_live(both());
        engine.set_on_air(on_air());
        for uuid in ["cam-layer", "live-x"] {
            engine.set_solo(uuid, true).unwrap();
            assert!(!strip_of(&engine, uuid).unwrap().muted, "on air: On");
            engine.edit_source(uuid, |s| s.muted = true).unwrap();
        }
        let copy = engine.config().clone();
        engine.load(copy);
        for uuid in ["cam-layer", "live-x"] {
            assert_eq!(engine.live_key(uuid), Some(7), "{uuid}: its sound plays on");
        }
        engine.sync_live(both());
        engine.set_on_air(on_air());
        let shown = engine.snapshot();
        for uuid in ["cam-layer", "live-x"] {
            assert!(shown.sources.iter().any(|s| s.uuid == uuid && s.solo), "{uuid}: soloed still");
            assert!(strip_of(&engine, uuid).unwrap().muted, "{uuid}: off by hand on air, stays off");
        }
    }

    /// A show an older Nida saved with a strip for every layer, opened: a
    /// source without a strip is given the first of its layers' that has
    /// one, as it was set — a stream, whose layers that Nida fed through
    /// one receiver and one sink, theirs only if they all have one and say
    /// the same — copied, the layers' left for that Nida.
    /// Once for a show: it is marked, saved so, and a layer's strip is not
    /// looked at again — not by the source once it has its own, not by
    /// another source the layer shows later. Sources whose layers' strips
    /// were set differently are given back, to tell the operator.
    #[test]
    fn a_show_opened_gives_a_source_the_strip_a_layer_had_once() {
        let of_layer = |engine: &mut AudioEngine, layer: &str, gain_db: f32, auto: bool| {
            let mut strip = strip_of(engine, "seed").expect("a strip to copy");
            strip.uuid = layer.into();
            strip.gain_db = gain_db;
            strip.auto = auto;
            engine.config.strips.push(strip);
        };
        let source = |uuid: &str, decks: &[&str], last_fed: bool| {
            (
                uuid.to_string(),
                decks.iter().map(|d| (*d).to_string()).collect::<Vec<_>>(),
                last_fed,
            )
        };
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("seed", &["s"])]);
        for (layer, gain_db, auto) in [
            ("d2", -3.0, false),
            ("d3", -9.0, true),
            ("s1", -2.0, false),
            ("s2", -8.0, true),
            ("e1", -5.0, false),
            ("e2", -5.0, false),
            // Both with Audio Auto, their faders apart: the louder must not
            // speak for the one pulled down.
            ("g1", -1.0, true),
            ("g2", -2.0, true),
            // Alike but for one send's level: unity, and pulled to silence.
            ("k1", -4.0, true),
            ("k2", -4.0, true),
            // Alike but for the balance: one centred, one hard left — of a
            // source with its sound on the right, the silent one.
            ("p1", -5.5, true),
            ("p2", -5.5, true),
            // Alike in what they do: one's send "as its bus takes it", the
            // other's set by hand to that very point.
            ("q1", -6.5, true),
            ("q2", -6.5, true),
            // Alike in what they do: a compressor switched out on both,
            // left at another threshold on one.
            ("r1", -8.5, true),
            ("r2", -8.5, true),
            // Alike but for On, by hand: one On, one Off — heard, there.
            ("t1", -3.5, false),
            ("t2", -3.5, false),
            // Alike in what they do: no Audio Auto on either, and one told
            // where to look for it all the same.
            ("u1", -4.5, false),
            ("u2", -4.5, false),
            // Both with Audio Auto, one of them on air when the show was
            // saved, so On: no difference between their strips.
            ("h1", -7.0, true),
            ("h2", -7.0, true),
            // Alike but for where they are sent: the first to Master, the
            // second nowhere.
            ("m1", -1.5, true),
            ("m2", -1.5, true),
            // A stream's, alike in all they do, both On by hand — one told
            // where to look for Audio Auto, which neither has.
            ("v1", -7.5, false),
            ("v2", -7.5, false),
            // A stream's first layer; its second never had a strip.
            ("w1", -6.0, false),
            // A stream's, both with Audio Auto, one on air when it was saved.
            ("j1", -6.2, true),
            ("j2", -6.2, true),
            // A stream's, alike but for On, by hand: one On, one Off.
            ("z1", -6.4, false),
            ("z2", -6.4, false),
        ] {
            of_layer(&mut engine, layer, gain_db, auto);
        }
        // (The two set alike: On by hand, both.)
        for alike in ["e1", "e2", "v1", "v2", "z2"] {
            engine.config.strips.iter_mut().find(|s| s.uuid == alike).unwrap().muted = false;
        }
        let sent_nowhere = engine.config.strips.iter_mut().find(|s| s.uuid == "m2").unwrap();
        assert!(!sent_nowhere.sends.is_empty(), "sent to Master as it was made");
        let to_master = sent_nowhere.sends[0].clone();
        sent_nowhere.sends.clear();
        let pulled_down = engine.config.strips.iter_mut().find(|s| s.uuid == "k2").unwrap();
        pulled_down.send_settings.insert(
            to_master.clone(),
            SendConfig {
                gain_db: -96.0,
                ..SendConfig::default()
            },
        );
        engine.config.strips.iter_mut().find(|s| s.uuid == "p2").unwrap().balance = -1.0;
        engine.config.strips.iter_mut().find(|s| s.uuid == "t2").unwrap().muted = false;
        engine.config.strips.iter_mut().find(|s| s.uuid == "u2").unwrap().follow = Some(FOLLOW_MAIN.to_string());
        let switched_out = engine.config.strips.iter_mut().find(|s| s.uuid == "r2").unwrap();
        assert!(!switched_out.compressor.enabled);
        switched_out.compressor.threshold_db -= 6.0;
        let by_hand = engine.config.strips.iter_mut().find(|s| s.uuid == "q2").unwrap();
        by_hand.send_settings.insert(
            to_master,
            SendConfig {
                gain_db: 0.0,
                mode: SendMode::Post,
            },
        );
        engine.config.strips.iter_mut().find(|s| s.uuid == "v2").unwrap().follow = Some(FOLLOW_MAIN.to_string());
        for on_air_then in ["h2", "j2"] {
            let on_air_then = engine.config.strips.iter_mut().find(|s| s.uuid == on_air_then).unwrap();
            on_air_then.muted = !on_air_then.muted;
        }
        // Loading settings looks nothing over: the scene may not be theirs.
        // The show's loader does, its scene loaded with them.
        let mut older = engine.config().clone();
        older.live_by_source = false;
        engine.load(older);
        assert!(!engine.config().live_by_source, "an older Nida's show");
        assert!(strip_of(&engine, "live-x").is_none());

        let shows = [
            // An NDI source: d1 never had a strip; d2 is the first that has.
            source("live-x", &["d1", "d2", "d3"], false),
            // A stream, its two layers' strips set differently: which of
            // them was fed is not in the file.
            source("live-s", &["s1", "s2"], true),
            // Two layers set alike in everything: nothing to tell.
            source("live-e", &["e1", "e2"], false),
            source("live-g", &["g1", "g2"], false),
            source("live-h", &["h1", "h2"], false),
            source("live-m", &["m1", "m2"], false),
            source("live-k", &["k1", "k2"], false),
            source("live-p", &["p1", "p2"], false),
            source("live-q", &["q1", "q2"], false),
            source("live-r", &["r1", "r2"], false),
            source("live-t", &["t1", "t2"], false),
            source("live-u", &["u1", "u2"], false),
            source("live-v", &["v1", "v2"], true),
            source("live-w", &["w1", "w2"], true),
            source("live-j", &["j1", "j2"], true),
            source("live-z", &["z1", "z2"], true),
            source("live-none", &["n1"], false),
        ];
        let differing = engine.adopt_layer_strips(&shows);
        assert_eq!(
            differing,
            vec![
                "live-x".to_string(),
                "live-s".to_string(),
                "live-g".to_string(),
                "live-m".to_string(),
                "live-k".to_string(),
                "live-p".to_string(),
                "live-w".to_string(),
                "live-z".to_string()
            ],
            "set differently — a level alone; a stream's, or one of them missing, or On apart by hand: told"
        );
        // Sent to different buses: the second input on air would bring the
        // source up on a bus that input was never sent to. Off, by hand.
        let sent_apart = strip_of(&engine, "live-m").unwrap();
        assert!(sent_apart.muted && !sent_apart.auto, "sent differently: Off, no Audio Auto");
        assert!(!sent_apart.sends.is_empty(), "the first's sends, to be looked at");
        let level_apart = strip_of(&engine, "live-g").unwrap();
        assert!((level_apart.gain_db + 1.0).abs() < 1e-6, "the first's level, to be looked at");
        assert!(level_apart.muted && !level_apart.auto, "faders apart: Off, no Audio Auto");
        let pulled = strip_of(&engine, "live-k").unwrap();
        assert!(pulled.muted && !pulled.auto, "a send pulled to silence on one: Off");
        let panned = strip_of(&engine, "live-p").unwrap();
        assert!(panned.muted && !panned.auto, "balance apart: Off — one may be the silent side");
        let same_effect = strip_of(&engine, "live-q").unwrap();
        assert!(same_effect.auto, "a send set by hand to what its bus gives anyway: alike");
        assert_eq!(same_effect.layers, vec!["q1".to_string(), "q2".to_string()], "its layers'");
        assert!(strip_of(&engine, "live-r").unwrap().auto, "processing switched out does nothing: alike");
        assert!(!strip_of(&engine, "live-t").unwrap().muted, "one of them On by hand: heard there, On here");
        assert!(strip_of(&engine, "live-u").is_some_and(|s| s.muted && !s.auto), "alike: the first's");
        let one_on_air = strip_of(&engine, "live-h").unwrap();
        assert!(one_on_air.auto, "one on air then: Audio Auto kept, untold");
        assert!(!one_on_air.muted, "On, as the one of its layers that was on air");
        // Its sound coming later, by those layers: as the show had them —
        // On by hand. (By another layer it would be an input new to it.)
        engine.sync_live(vec![live("live-e", &["e1", "e2"])]);
        assert!(!strip_of(&engine, "live-e").unwrap().muted, "On at its first sound, as its layers were");
        let given = strip_of(&engine, "live-x").expect("the source's strip");
        assert!((given.gain_db + 3.0).abs() < 1e-6, "the first layer's: {}", given.gain_db);
        assert!(!given.auto && given.muted, "one Off by hand, one with Audio Auto: Off, and no Audio Auto");
        assert!(strip_of(&engine, "d2").is_some(), "the layer's is left, for the older Nida");
        let stream = strip_of(&engine, "live-s").expect("the stream's strip");
        assert!((stream.gain_db + 8.0).abs() < 1e-6, "the last layer's, to be looked at: {}", stream.gain_db);
        assert!(stream.muted && !stream.auto, "which of the two was fed is not known: Off, no Audio Auto");
        let alike = strip_of(&engine, "live-v").expect("a stream's strip");
        assert!(!alike.muted && !alike.auto, "all its layers' say the same: On by hand, as they say");
        let one_missing = strip_of(&engine, "live-w").expect("a stream's strip");
        assert!(one_missing.muted && !one_missing.auto, "a layer without one may have been the one fed: Off");
        assert!(strip_of(&engine, "live-j").unwrap().auto, "a stream on air then: Audio Auto kept, untold");
        let on_apart = strip_of(&engine, "live-z").expect("a stream's strip");
        assert!(on_apart.muted && !on_apart.auto, "one On by hand, one Off: which was heard is not known: Off");
        assert!((strip_of(&engine, "live-e").unwrap().gain_db + 5.0).abs() < 1e-6);
        assert!(strip_of(&engine, "live-none").is_none(), "no layer of it had one");

        // Marked, and saved so: not looked over again — a source without a
        // strip gets none of a layer's, whatever the layers hold.
        assert!(engine.config().live_by_source);
        let saved = serde_json::to_string(engine.config()).unwrap();
        assert!(saved.contains("\"live_by_source\":true"), "{saved}");
        let again = [source("live-late", &["d3"], false), source("live-x", &["d3"], false)];
        assert!(engine.adopt_layer_strips(&again).is_empty());
        assert!(strip_of(&engine, "live-late").is_none(), "a layer's strip is not taken after");
        assert_eq!(engine.config().strips.iter().filter(|s| s.uuid == "live-x").count(), 1);

        // Nor with no show opened: another source a layer shows later gets
        // a new strip — and off, in a show set so.
        engine.set_live_starts_off(true);
        engine.sync_live(vec![live("seed", &["s"]), live("live-y", &["d3"])]);
        let fresh = strip_of(&engine, "live-y").expect("its own strip");
        assert!(fresh.gain_db.abs() < 1e-6, "not the layer's: {}", fresh.gain_db);
        assert!(!fresh.auto && fresh.muted, "new: off, as the show has it");

        // A show never opened by this Nida is not marked; one made by it is
        // not looked over twice.
        let older: AudioMixConfig = serde_json::from_str("{}").unwrap();
        assert!(!older.live_by_source);
    }

    /// The same show loaded again over itself changes nothing that is
    /// heard: what was on air still is, so Audio Auto presses nothing again
    /// — a source switched off by hand on air stays off — and a solo holds.
    /// A source still there that the settings loaded have no strip for (it
    /// joined since they were saved) keeps the one it has, as set. Another
    /// show's settings are that show's: nothing of the running one is kept.
    #[test]
    fn the_same_show_loaded_again_keeps_what_is_heard() {
        let mut engine = AudioEngine::new();
        engine.sync_live(vec![live("live-x", &["d1"])]);
        let on_air = || -> HashMap<String, f32> { [("live-x".to_string(), 1.0)].into_iter().collect() };
        engine.set_on_air(on_air());
        assert!(!strip_of(&engine, "live-x").unwrap().muted, "pressed as it went on air");
        engine.edit_source("live-x", |s| s.muted = true).unwrap();
        engine.set_solo("live-x", true).unwrap();
        let show = engine.config().clone();
        engine.reload(show);
        engine.sync_live(vec![live("live-x", &["d1"])]);
        assert_eq!(
            engine.config().strips.iter().filter(|s| s.uuid == "live-x").count(),
            1,
            "the show's own strip, and no other beside it"
        );
        engine.set_on_air(on_air());
        assert!(strip_of(&engine, "live-x").unwrap().muted, "off by hand: it stays off");
        assert!(engine.snapshot().sources.iter().any(|s| s.uuid == "live-x" && s.solo));

        // A copy of the show from before the source had a strip: it keeps
        // the one it has, as set — off by hand stays off, on stays on.
        for off_by_hand in [true, false] {
            engine.edit_source("live-x", |s| s.muted = off_by_hand).unwrap();
            engine.edit_source("live-x", |s| s.gain_db = -4.0).unwrap();
            engine.set_on_air(on_air());
            let mut before = engine.config().clone();
            before.strips.clear();
            engine.reload(before);
            let at_once = strip_of(&engine, "live-x").expect("kept from the moment of the reload");
            assert_eq!(at_once.muted, off_by_hand);
            engine.sync_live(vec![live("live-x", &["d1"])]);
            let kept = strip_of(&engine, "live-x").expect("the strip it had");
            assert!((kept.gain_db + 4.0).abs() < 1e-6, "as set");
            engine.set_on_air(on_air());
            assert_eq!(
                strip_of(&engine, "live-x").unwrap().muted,
                off_by_hand,
                "as the operator had it"
            );
            assert!(engine.snapshot().sources.iter().any(|s| s.uuid == "live-x"), "and shown");
        }

        // A source the scene loaded has, its input still opening — no sound
        // from it yet: its strip is there already, as it was set, and
        // nothing else is given it. It has it when its sound is back.
        engine.edit_source("live-x", |s| s.gain_db = -4.0).unwrap();
        let mut before = engine.config().clone();
        before.strips.clear();
        engine.reload(before);
        let mut opening = live("live-x", &["d1"]);
        opening.key = NO_FEED;
        engine.sync_live(vec![live("live-other", &["d2"]), opening]);
        assert!((strip_of(&engine, "live-x").unwrap().gain_db + 4.0).abs() < 1e-6, "kept for it");
        assert!(strip_of(&engine, "live-other").unwrap().gain_db.abs() < 1e-6, "another's: its own");
        engine.sync_live(vec![live("live-other", &["d2"]), live("live-x", &["d1"])]);
        assert!((strip_of(&engine, "live-x").unwrap().gain_db + 4.0).abs() < 1e-6, "as it was set");
        assert_eq!(engine.config().strips.iter().filter(|s| s.uuid == "live-x").count(), 1);

        // ANOTHER show opened over the running one, which has the source on
        // an input of its own and no strip for it: a new one — off, where
        // that show has new live sound start off — not the running show's.
        // (Its sound is not stopped by the load: the show's scene decides.
        // The very input still there — a copy of the show, saved before the
        // source's first sound — the strip it has goes on: the test below.)
        engine.edit_source("live-x", |s| {
            s.gain_db = -4.0;
            s.muted = false;
            s.auto = false;
        })
        .unwrap();
        let mut other = engine.config().clone();
        other.strips.clear();
        other.live_starts_off = true;
        engine.load(other);
        assert_eq!(engine.live_key("live-x"), Some(7), "its sound is the scene's to stop");
        engine.sync_live(vec![live("live-x", &["d9"])]);
        let fresh = strip_of(&engine, "live-x").expect("a strip of that show's");
        assert!(fresh.gain_db.abs() < 1e-6 && fresh.muted && !fresh.auto, "new, as that show has it");

        // A new strip has seen nothing on air: the source on air in the
        // show before and on air in this one, its new strip comes on with
        // Audio Auto — it is not left off for having been on air already.
        engine.set_live_starts_off(false);
        engine.edit_source("live-x", |s| {
            s.auto = true;
            s.muted = false;
        })
        .unwrap();
        engine.set_on_air(on_air());
        engine.set_solo("live-x", true).unwrap();
        let mut third = engine.config().clone();
        third.strips.clear();
        engine.load(third);
        engine.sync_live(vec![live("live-x", &["d7"])]);
        assert!(strip_of(&engine, "live-x").unwrap().muted, "new: off till it is seen on air");
        assert!(!engine.snapshot().sources.iter().any(|s| s.solo), "a new strip is not soloed");
        engine.set_on_air(on_air());
        assert!(!strip_of(&engine, "live-x").unwrap().muted, "on air as that show opens: on");
    }

    /// The same show loaded again keeps a running strip only for a source
    /// the loaded scene has: one that is not in the show loaded and is
    /// added again later is new — off, in a show set so. And a kept strip
    /// is sent where it was sent as far as those buses are still there —
    /// never somewhere it was not sent: its bus gone, it is sent nowhere,
    /// and the mixer says so, rather than come up on another bus at a
    /// level and point nobody chose.
    #[test]
    fn a_reload_keeps_strips_only_for_sources_the_scene_has_and_sends_them_nowhere_new() {
        let mut engine = AudioEngine::new();
        engine.set_live_starts_off(true);
        engine.sync_live(vec![live("live-x", &["d1"]), live("live-y", &["d2"])]);
        for uuid in ["live-x", "live-y"] {
            engine
                .edit_source(uuid, |s| {
                    s.muted = false;
                    s.gain_db = -4.0;
                })
                .unwrap();
        }
        let mut before = engine.config().clone();
        before.strips.clear();
        engine.reload(before);
        // The scene loaded has y, not x.
        engine.sync_live(vec![live("live-y", &["d2"])]);
        assert!(strip_of(&engine, "live-x").is_none(), "not in the show loaded: let go");
        assert_eq!(engine.live_key("live-x"), None, "and its sound with it");
        assert_eq!(engine.live_key("live-y"), Some(7), "the other's plays on");
        assert!((strip_of(&engine, "live-y").unwrap().gain_db + 4.0).abs() < 1e-6, "kept");
        engine.sync_live(vec![live("live-y", &["d2"]), live("live-x", &["d9"])]);
        let again = strip_of(&engine, "live-x").expect("a strip");
        assert!(again.muted && !again.auto && again.gain_db.abs() < 1e-6, "added again: new, off");

        // Settings with other buses: the Master it was sent to is not there.
        let mut engine = AudioEngine::new();
        let aux = engine.add_bus("Aux");
        engine.sync_live(vec![live("live-x", &["d1"]), live("live-a", &["d2"])]);
        engine.edit_source("live-a", |s| s.sends.push(aux.clone())).unwrap();
        let old_master = engine.default_bus().expect("Master").to_string();
        let mut other_buses = engine.config().clone();
        other_buses.strips.clear();
        other_buses.buses.retain(|bus| bus.uuid == aux);
        other_buses.buses.extend(AudioMixConfig::with_master().buses);
        engine.reload(other_buses);
        assert_ne!(engine.default_bus(), Some(old_master.as_str()), "another first bus");
        assert!(strip_of(&engine, "live-x").unwrap().sends.is_empty(), "sent nowhere it was not");
        assert_eq!(strip_of(&engine, "live-a").unwrap().sends, vec![aux], "where it still can be");
    }

    /// A source running and heard, its strip switched On by hand, in a show
    /// an older Nida saved with that layer's strip Off: the same show
    /// loaded again (a copy from before brought back) is what the copy
    /// says of that layer — Off, at the load itself, as it was when every
    /// layer had its strip. A copy with this input's strip On: On at once.
    #[test]
    fn a_running_source_is_heard_through_a_reload_and_is_another_shows_when_opened_as_one() {
        let mut engine = AudioEngine::new();
        let master = engine.default_bus().expect("Master").to_string();
        let (tx, rx) = crossbeam_channel::unbounded();
        let afresh = rx.clone();
        let mut running = live("live-x", &["d1"]);
        running.feed = Some(LiveFeed {
            rx,
            rate: 44_100,
            channels: 2,
        });
        engine.sync_live(vec![running]);
        engine
            .edit_source("live-x", |s| {
                s.auto = false;
                s.muted = false;
            })
            .unwrap();
        let sending = Arc::new(AtomicBool::new(true));
        let sender = {
            let sending = sending.clone();
            std::thread::spawn(move || {
                let frame = vec![0.5_f32; 2 * 1470];
                while sending.load(Ordering::Relaxed) {
                    let _ = tx.send(crate::audio::PcmChunk {
                        samples: frame.clone(),
                        lost_before: 0,
                    });
                    std::thread::sleep(Duration::from_micros(33_333));
                }
            })
        };
        let before = loudest(&engine, &master, 0.5);

        // The show as an older Nida saved it: its layer's strip, Off.
        let mut legacy = engine.config().clone();
        legacy.live_by_source = false;
        legacy.strips.retain(|s| s.uuid != "live-x");
        let mut of_layer = strip_of(&engine, "live-x").unwrap();
        of_layer.uuid = "d1".into();
        of_layer.muted = true;
        legacy.strips.push(of_layer);
        let layers = [("live-x".to_string(), vec!["d1".to_string()], false)];

        engine.reload(legacy.clone());
        // At the reload itself — the loader has yet to rebuild the scene —
        // the strip the copy has under this very layer is this input's.
        assert!(strip_of(&engine, "live-x").unwrap().muted, "Off at once, as the copy says of its layer");
        std::thread::sleep(Duration::from_millis(150));
        let at_the_reload = loudest(&engine, &master, 0.3);
        engine.adopt_layer_strips(&layers);
        engine.sync_live(vec![live("live-x", &["d1"])]);
        assert!(strip_of(&engine, "live-x").unwrap().muted, "Off, as the copy brought back says");
        assert_eq!(engine.config().strips.iter().filter(|s| s.uuid == "live-x").count(), 1);
        std::thread::sleep(Duration::from_millis(150));
        let through = loudest(&engine, &master, 0.4);
        assert!(at_the_reload < 1e-4, "Off from the reload itself: peak {at_the_reload}");

        // A copy of the show with this very input's strip On in it: On at
        // once, as it says — the same input.
        let mut on_in_it = engine.config().clone();
        on_in_it.live_by_source = true;
        on_in_it.strips.iter_mut().find(|s| s.uuid == "live-x").unwrap().muted = false;
        engine.load(on_in_it);
        assert!(!strip_of(&engine, "live-x").unwrap().muted, "On in the settings loaded");
        std::thread::sleep(Duration::from_millis(150));
        let between = loudest(&engine, &master, 0.3);
        assert!(between > 0.3, "On at once, the same input: peak {between}");
        engine.sync_live(vec![live("live-x", &["d1"])]);
        std::thread::sleep(Duration::from_millis(150));
        let in_it = loudest(&engine, &master, 0.3);
        assert!(in_it > 0.3, "that show has it On: peak {in_it}");

        engine.load(legacy);
        engine.adopt_layer_strips(&layers);
        let mut again = live("live-x", &["d1"]);
        again.feed = Some(LiveFeed {
            rx: afresh,
            rate: 44_100,
            channels: 2,
        });
        engine.sync_live(vec![again]);
        assert!(strip_of(&engine, "live-x").unwrap().muted, "Off, as that show has it");
        std::thread::sleep(Duration::from_millis(150));
        let as_another = loudest(&engine, &master, 0.4);
        sending.store(false, Ordering::Relaxed);
        let _ = sender.join();
        assert!(before > 0.3, "heard before: peak {before}");
        assert!(through < 1e-4, "Off after the reload, as the copy says: peak {through}");
        assert!(as_another < 1e-4, "silent as another show's Off strip: peak {as_another}");
    }

    #[test]
    fn audio_auto_presses_and_releases_the_on_button_with_the_picture() {
        let mut engine = with_clip("d1");
        assert!(strip(&engine).auto, "on for a new clip");
        assert!(strip(&engine).muted, "off until it goes on air");
        engine.set_on_air(HashMap::new());
        assert!(strip(&engine).muted);

        // A fade starting: pressed at once, the sound coming in with it.
        engine.set_on_air(at(0.3));
        assert!(!strip(&engine).muted);
        assert!((gate(&engine) - 0.3).abs() < 1e-6);
        engine.set_on_air(at(1.0));
        assert!((gate(&engine) - 1.0).abs() < 1e-6);

        // The operator turns it off on air; it stays off while on air…
        engine.edit_source("d1", |s| s.muted = true).unwrap();
        engine.set_on_air(at(1.0));
        engine.set_on_air(at(0.5));
        assert!(strip(&engine).muted, "the operator's choice holds on air");
        // …and leaving then coming back presses it again.
        engine.set_on_air(HashMap::new());
        engine.set_on_air(at(1.0));
        assert!(!strip(&engine).muted);

        // Fading out: the sound goes with the picture, then the button.
        engine.set_on_air(at(0.4));
        assert!(!strip(&engine).muted && (gate(&engine) - 0.4).abs() < 1e-6);
        engine.set_on_air(HashMap::new());
        assert!(strip(&engine).muted);
        assert!(
            (gate(&engine) - 1.0).abs() < 1e-6,
            "steady off air: the button decides"
        );
    }

    #[test]
    fn without_audio_auto_nothing_moves_the_on_button() {
        let mut engine = with_clip("d1");
        engine
            .edit_source("d1", |s| {
                s.auto = false;
                s.muted = false;
            })
            .unwrap();
        engine.set_on_air(HashMap::new());
        assert!(!strip(&engine).muted);
        engine.set_on_air(at(0.5));
        assert!(
            (gate(&engine) - 1.0).abs() < 1e-6,
            "no fade without Audio Auto"
        );
    }

    /// A rundown step fading a clip out — music on no screen, Audio Auto
    /// off — turns its sound down, and back up once let go; with Audio Auto
    /// fading it too, the two multiply.
    #[test]
    fn a_rundown_step_fades_a_sound_out_with_or_without_audio_auto() {
        let mut engine = with_clip("d1");
        engine
            .edit_source("d1", |s| {
                s.auto = false;
                s.muted = false;
            })
            .unwrap();
        engine.set_on_air(HashMap::new());
        engine.set_step_fades(HashMap::from([("d1".to_string(), 0.25)]));
        assert!((gate(&engine) - 0.25).abs() < 1e-6, "{}", gate(&engine));
        engine.set_step_fades(HashMap::new());
        assert!((gate(&engine) - 1.0).abs() < 1e-6, "let go");

        engine.edit_source("d1", |s| s.auto = true).unwrap();
        engine.set_on_air(at(0.5));
        engine.set_step_fades(HashMap::from([("d1".to_string(), 0.5)]));
        assert!((gate(&engine) - 0.25).abs() < 1e-6, "both: {}", gate(&engine));
    }

    #[test]
    fn a_strip_saved_before_audio_auto_keeps_following_its_picture() {
        let old: AudioStripConfig =
            serde_json::from_str(r#"{"uuid":"d1","sends":["m"],"follow":"bus00001"}"#).unwrap();
        assert!(old.auto, "it followed a bus: Audio Auto");
        assert_eq!(old.follow, None, "now on air anywhere");
        let always: AudioStripConfig = serde_json::from_str(r#"{"uuid":"mic1"}"#).unwrap();
        assert!(!always.auto, "heard all the time: no Audio Auto");

        let new: AudioStripConfig =
            serde_json::from_str(r#"{"uuid":"d2","auto":true,"follow":"main","balance":-0.25}"#)
                .unwrap();
        assert!(new.auto);
        assert_eq!(new.follow.as_deref(), Some(FOLLOW_MAIN));
        let back: AudioStripConfig =
            serde_json::from_str(&serde_json::to_string(&new).unwrap()).unwrap();
        assert_eq!(back, new);
    }

    /// A source's delay is kept to 0–1000 ms, saved with the show — and left
    /// out of it at 0, so a show saved before there was one loads as it was —
    /// and reaches the mix.
    #[test]
    fn a_sources_delay_is_kept_in_range_saved_and_mixed() {
        let mut engine = with_clip("d1");
        for (asked, kept) in [
            (170.0, 170.0),
            (5_000.0, MAX_DELAY_MS),
            (-20.0, 0.0),
            (f32::NAN, 0.0),
        ] {
            engine
                .edit_source("d1", |s| s.delay_ms = asked)
                .expect("the clip");
            assert!(
                (strip(&engine).delay_ms - kept).abs() < 1e-6,
                "{asked} kept as {kept}"
            );
        }
        engine
            .edit_source("d1", |s| s.delay_ms = 170.0)
            .expect("the clip");
        let core = engine.core.lock().unwrap();
        let mixed = core
            .sources
            .iter()
            .find(|s| s.uuid == "d1")
            .expect("in the mix");
        assert!((mixed.delay_ms - 170.0).abs() < 1e-6);
        drop(core);

        let saved = serde_json::to_string(&strip(&engine)).unwrap();
        assert!(saved.contains("\"delay_ms\":170"), "{saved}");
        let back: AudioStripConfig = serde_json::from_str(&saved).unwrap();
        assert_eq!(back, strip(&engine));
        let old: AudioStripConfig = serde_json::from_str(r#"{"uuid":"d1"}"#).unwrap();
        assert_eq!(old.delay_ms, 0.0, "saved before there was one");
        engine
            .edit_source("d1", |s| s.delay_ms = 0.0)
            .expect("the clip");
        assert!(!serde_json::to_string(&strip(&engine))
            .unwrap()
            .contains("delay_ms"));
    }

    #[test]
    fn processing_settings_round_trip_and_old_shows_get_only_the_limiter() {
        let old: AudioStripConfig = serde_json::from_str(r#"{"uuid":"d1","auto":true}"#).unwrap();
        assert_eq!(old.compressor, CompressorConfig::default());
        assert!(!old.low_cut.enabled && !old.leveler.enabled && !old.compressor.enabled);
        let old_bus: AudioBusConfig =
            serde_json::from_str(r#"{"uuid":"main","name":"Master"}"#).unwrap();
        assert_eq!(old_bus.compressor, CompressorConfig::default());
        // A show saved before the limiter gets it on: it only ever acts on
        // what would otherwise be within 1 dB of clipping.
        assert_eq!(old_bus.limiter, LimiterConfig::default());
        assert!(old_bus.limiter.enabled);
        let mut engine = with_clip("d1");
        let config = CompressorConfig {
            enabled: true,
            ratio: 7.0,
            makeup_db: 3.0,
            ..CompressorConfig::default()
        };
        let limiter = LimiterConfig {
            ceiling_db: -2.0,
            ..LimiterConfig::default()
        };
        engine
            .edit_source("d1", |strip| {
                strip.compressor = config;
                strip.low_cut = LowCutConfig::speech();
                strip.leveler = LevelerConfig::speech();
            })
            .unwrap();
        let bus = engine.default_bus().unwrap().to_string();
        engine
            .edit_bus(&bus, |bus| {
                bus.compressor = config;
                bus.limiter = limiter;
            })
            .unwrap();
        let saved = serde_json::to_string(engine.config()).unwrap();
        let back: AudioMixConfig = serde_json::from_str(&saved).unwrap();
        assert_eq!(&back, engine.config());
        assert_eq!(back.strips[0].compressor, config);
        assert_eq!(back.strips[0].low_cut, LowCutConfig::speech());
        assert_eq!(back.strips[0].leveler, LevelerConfig::speech());
        assert_eq!(back.buses[0].compressor, config);
        assert_eq!(back.buses[0].limiter, limiter);
        let snapshot = engine.snapshot();
        assert_eq!(snapshot.sources[0].dynamics.low_cut, Some(LowCutConfig::speech()));
        assert_eq!(snapshot.buses[0].dynamics.limiter, Some(limiter));
        engine
            .edit_source("d1", |strip| strip.compressor.ratio = f32::NAN)
            .unwrap();
        assert_eq!(strip(&engine).compressor, CompressorConfig::default());
    }

    #[test]
    fn unrelated_edits_preserve_compressor_history_and_reconnect_recreates_it() {
        let mut engine = with_clip("d1");
        engine.stop.store(true, Ordering::Relaxed);
        engine.thread.take().unwrap().join().unwrap();
        let config = CompressorConfig {
            enabled: true,
            threshold_db: -30.0,
            ..CompressorConfig::default()
        };
        engine
            .edit_source("d1", |strip| strip.compressor = config)
            .unwrap();
        {
            let mut core = engine.core.lock().unwrap();
            let source = core
                .sources
                .iter_mut()
                .find(|source| source.uuid == "d1")
                .unwrap();
            let mut block = vec![[0.5; 2]; BLOCK_FRAMES];
            for _ in 0..10 {
                block.fill([0.5; 2]);
                source.dynamics.process(&mut block);
            }
        }
        let before = engine.snapshot().sources[0].dynamics.reduction_db;
        assert!(before > 10.0);
        engine
            .edit_source("d1", |strip| strip.gain_db = -6.0)
            .unwrap();
        assert_eq!(engine.snapshot().sources[0].dynamics.reduction_db, before);
        engine.load(engine.config().clone());
        assert_eq!(engine.snapshot().sources[0].dynamics.reduction_db, 0.0);
        engine.sync_clips(vec![]);
        engine.sync_clips(vec![ClipSource {
            deck_uuid: "d1".into(),
            name: "reconnected".into(),
            shared: Arc::new(ClipAudioShared::default()),
        }]);
        let snapshot = engine.snapshot();
        assert_eq!(snapshot.sources[0].dynamics.config, config);
        assert_eq!(snapshot.sources[0].dynamics.reduction_db, 0.0);
    }

    #[test]
    fn peak_reset_is_per_target_and_does_not_edit_audio_settings() {
        let mut engine=with_clip("d1");
        engine.stop.store(true,Ordering::Relaxed);
        engine.thread.take().unwrap().join().unwrap();
        let bus=engine.default_bus().unwrap().to_string();
        let config=engine.config().clone();
        {
            let mut core=engine.core.lock().unwrap();
            core.sources.iter_mut().find(|source|source.uuid=="d1").unwrap().held_peak=[0.5;2];
            core.buses.iter_mut().find(|target|target.uuid==bus).unwrap().held_peak=[1.0;2];
        }
        engine.reset_meter("d1", false).unwrap();
        assert_eq!(engine.snapshot().sources[0].peak_db,[-96.0;2]);
        assert_eq!(engine.snapshot().buses[0].peak_db,[0.0;2]);
        engine.reset_meter(&bus, true).unwrap();
        assert_eq!(engine.snapshot().buses[0].peak_db,[-96.0;2]);
        assert_eq!(engine.config(),&config);
    }

    #[test]
    fn resetting_a_buses_peak_keeps_its_loudness_and_resetting_loudness_keeps_its_peak() {
        let mut engine = with_clip("d1");
        engine.stop.store(true, Ordering::Relaxed);
        engine.thread.take().unwrap().join().unwrap();
        let bus = engine.default_bus().unwrap().to_string();
        {
            let mut core = engine.core.lock().unwrap();
            let target = core.buses.iter_mut().find(|b| b.uuid == bus).unwrap();
            let tone: Vec<reader::Frame> = (0..BLOCK_FRAMES)
                .map(|i| {
                    let v = 0.1 * (i as f32 * 0.13).sin();
                    [v, v]
                })
                .collect();
            for _ in 0..200 {
                let mut block = tone.clone();
                target.dynamics.process_post(&mut block);
            }
            target.held_peak = [0.1; 2];
        }
        let loudness = |e: &AudioEngine| {
            e.snapshot().buses[0]
                .dynamics
                .loudness
                .unwrap()
                .integrated_lufs
        };
        assert!(loudness(&engine).is_some());
        engine.reset_meter(&bus, true).unwrap();
        assert!(
            loudness(&engine).is_some(),
            "the peak reset left the loudness"
        );
        engine.core.lock().unwrap().buses[0].held_peak = [0.1; 2];
        engine.reset_loudness(&bus);
        assert_eq!(loudness(&engine), None);
        assert_eq!(engine.core.lock().unwrap().buses[0].held_peak, [0.1; 2]);
    }
}
