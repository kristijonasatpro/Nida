//! Stream receive — background ffmpeg decode thread → shared buffer → GPU upload.
//!
//! SRT output streaming is handled per-output via `FfmpegSubprocess` in
//! `src/renderer/subprocess.rs`. This module handles stream *input* (receiving
//! video from SRT/HLS/DASH sources and displaying them as deck sources).
//!
//! Architecture mirrors `NdiManager`: background thread decodes frames into
//! `Arc<Mutex<Option<Vec<u8>>>>`, main thread uploads to GPU each frame.

use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    Arc, Mutex,
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Serializes decoder creation (`avcodec_open2`). Held only while a decoder
/// opens — never while a stream connects: a listener waiting for its sender
/// would hold every other stream input waiting with it.
static FFMPEG_INIT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Receive threads running, of every manager: those of inputs taken off
/// too, which are let go of and end by themselves (see
/// [`StreamManager::stop_receive`]). Counted so that a quit can wait for
/// the last of them ([`ended_within`]).
static RECEIVING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// One receive thread, counted while it runs.
struct Counted;

impl Counted {
    fn new() -> Self {
        RECEIVING.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        RECEIVING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Says in the log that a receive thread has ended, when dropped: after
/// everything the thread opened — its connection closed.
struct Ended(String);

impl Drop for Ended {
    fn drop(&mut self) {
        log::info!("Stream receive thread ended for '{}'", self.0);
    }
}

/// Wait, `patience` at the most, for every receive thread to have ended —
/// each told to stop already — and say how many still run.
///
/// For a quit: a thread still inside the SRT library when the process goes
/// brought it down — the library's own state is taken apart at exit under
/// a thread waiting in it, or under its worker answering a connect ("Nida
/// quit unexpectedly", twice on KJ's Mac, 8 Dec 2026: `srt::CEPoll::wait`,
/// `srt::CUDT::postConnect`). A thread that has ended has closed its
/// connection, and the library with the last of them.
pub fn ended_within(patience: Duration) -> usize {
    let until = Instant::now() + patience;
    loop {
        let running = RECEIVING.load(Ordering::SeqCst);
        if running == 0 || Instant::now() >= until {
            return running;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A stream's latest picture, RGBA at the stream's own size — or, of a
/// picture of more than eight bits, its planes (see [`Deep`]).
struct StreamFrame {
    data: Vec<u8>,
    width: u32,
    height: u32,
    deep: Option<Deep>,
}

/// A picture kept at its bits (ten from a camera's HEVC, where RGBA here
/// has eight): `StreamFrame::data` holds its luma samples row by row, 16
/// bits each with the picture's bits at the top, then its colour planes'
/// samples, Cb and Cr side by side — for the GPU to make the picture of
/// (see `renderer::yuv_planes`).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Deep {
    /// The colour planes' size, each.
    chroma: (u32, u32),
    encoding: crate::renderer::yuv_planes::PlanesEncoding,
}

/// Whether pictures of more than eight bits are kept at their bits: set as
/// a receiver starts on a GPU that takes 16-bit planes (and not with
/// `NIDA_STREAM_8BIT` set — the way back, should a source come out wrong).
static DEEP: AtomicBool = AtomicBool::new(false);

/// Where a receive thread leaves its latest picture.
type FrameSlot = Mutex<Option<StreamFrame>>;

/// A stream's sound: its format once some has come, and where it goes (the
/// audio mixer, as a strip of its own, as NDI's sound).
#[derive(Default)]
struct StreamAudio {
    /// Sample rate << 16 | channels; 0 until the first sound comes.
    format: AtomicU64,
    /// Counts format changes: whoever listens picks the sound up afresh.
    generation: AtomicU32,
    /// The audio mixer's end, once it listens.
    sink: Mutex<Option<crossbeam_channel::Sender<crate::audio::PcmChunk>>>,
}

impl StreamAudio {
    /// Pass on interleaved stereo sound at `rate`, noting a change of rate.
    fn take(&self, samples: Vec<f32>, rate: u32) {
        let format = u64::from(rate) << 16 | 2;
        let Ok(mut sink) = self.sink.lock() else {
            return;
        };
        if self.format.swap(format, Ordering::SeqCst) != format {
            self.generation.fetch_add(1, Ordering::SeqCst);
            *sink = None;
            log::info!("Stream sound: {rate} Hz");
        }
        let Some(tx) = sink.as_ref() else {
            return;
        };
        if let Err(crossbeam_channel::TrySendError::Disconnected(_)) =
            tx.try_send(crate::audio::PcmChunk {
                samples,
                lost_before: 0,
            })
        {
            *sink = None;
        }
    }

    /// (sample rate, channels, generation), once sound has come.
    fn format(&self) -> Option<(u32, u16, u32)> {
        let format = self.format.load(Ordering::SeqCst);
        let rate = u32::try_from(format >> 16).ok()?;
        let channels = u16::try_from(format & 0xffff).ok()?;
        (rate > 0 && channels > 0).then(|| (rate, channels, self.generation.load(Ordering::SeqCst)))
    }
}

/// A stream's sound decoder, and the resampler to interleaved stereo at
/// its own rate.
struct SoundDecoder {
    stream: usize,
    decoder: ffmpeg_next::decoder::Audio,
    resampler: Option<ffmpeg_next::software::resampling::Context>,
    decoded: ffmpeg_next::frame::Audio,
}

impl SoundDecoder {
    /// The sound of `ctx`'s best audio stream; `None` when it has none, or
    /// none that decodes.
    fn open(ctx: &ffmpeg_next::format::context::Input) -> Option<Self> {
        let stream = ctx.streams().best(ffmpeg_next::media::Type::Audio)?;
        let decoder = {
            let _guard = FFMPEG_INIT_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ffmpeg_next::codec::context::Context::from_parameters(stream.parameters())
                .and_then(|c| c.decoder().audio())
        };
        match decoder {
            Ok(decoder) => Some(Self {
                stream: stream.index(),
                decoder,
                resampler: None,
                decoded: ffmpeg_next::frame::Audio::empty(),
            }),
            Err(e) => {
                log::warn!("Stream sound will not decode: {e}");
                None
            }
        }
    }

    /// Decode a packet of sound into `audio` — or, not to be `heard`,
    /// decode it and let it go (the decoder keeps its place in the stream).
    fn decode(&mut self, packet: &ffmpeg_next::Packet, audio: &StreamAudio, heard: bool) {
        use ffmpeg_next::format::sample::Type as SampleType;
        use ffmpeg_next::format::Sample;
        // A corrupt packet costs a moment of sound, not the stream.
        if self.decoder.send_packet(packet).is_err() {
            return;
        }
        while self.decoder.receive_frame(&mut self.decoded).is_ok() {
            if !heard {
                continue;
            }
            let rate = self.decoded.rate().max(1);
            let mut layout = self.decoded.channel_layout();
            if layout.is_empty() {
                layout =
                    ffmpeg_next::ChannelLayout::default(i32::from(self.decoded.channels().max(1)));
                self.decoded.set_channel_layout(layout);
            }
            let format = self.decoded.format();
            let stale = self.resampler.as_ref().is_none_or(|r| {
                let input = r.input();
                input.format != format || input.rate != rate || input.channel_layout != layout
            });
            if stale {
                self.resampler = ffmpeg_next::software::resampling::Context::get(
                    format,
                    layout,
                    rate,
                    Sample::F32(SampleType::Packed),
                    ffmpeg_next::ChannelLayout::STEREO,
                    rate,
                )
                .ok();
            }
            let Some(resampler) = self.resampler.as_mut() else {
                return;
            };
            let mut converted = ffmpeg_next::frame::Audio::new(
                Sample::F32(SampleType::Packed),
                self.decoded.samples() + 256,
                ffmpeg_next::ChannelLayout::STEREO,
            );
            if resampler.run(&self.decoded, &mut converted).is_err() {
                continue;
            }
            let n = converted.samples();
            let samples = converted.data(0)[..n * 8]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b))
                .collect();
            audio.take(samples, rate);
        }
    }
}

/// The largest picture a stream is received at: a larger one is scaled to
/// fit within it.
const MAX_SIZE: (u32, u32) = (3840, 2160);

/// Shows a stream's frames at the times they carry, not as they arrive:
/// HLS arrives a segment at a time, RTMP and SRT in network bursts, and a
/// frame shown on arrival stutters and then freezes.
#[derive(Default)]
struct Pacer {
    /// When the frame at stream time `.1` is shown.
    clock: Option<(Instant, f64)>,
}

impl Pacer {
    /// Held in hand when the clock starts, to ride out the network's
    /// unevenness.
    const HOLD: f64 = 0.1;
    /// A frame this far behind its time, or this far ahead, means the
    /// stream's clock jumped (a new sender, a reconnect, a stall): the
    /// clock starts again from it.
    const LATE: f64 = 0.5;
    const FAR: f64 = 3.0;

    /// How long to wait before showing the frame at `at` on the stream's
    /// clock; no wait for a frame without a time.
    fn wait(&mut self, at: Option<f64>, now: Instant) -> Duration {
        let Some(at) = at else {
            return Duration::ZERO;
        };
        if let Some((start, first)) = self.clock {
            let since = if now >= start {
                now.duration_since(start).as_secs_f64()
            } else {
                -start.duration_since(now).as_secs_f64()
            };
            let ahead = (at - first) - since;
            if (-Self::LATE..=Self::FAR).contains(&ahead) {
                return Duration::from_secs_f64(ahead.max(0.0));
            }
        }
        let hold = Duration::from_secs_f64(Self::HOLD);
        self.clock = Some((now + hold, at));
        hold
    }
}

/// Shows a LIVE stream's frames — SRT, RTMP: a camera, an encoder sending as
/// it goes — as soon after they come as keeps them even.
///
/// [`Pacer`] starts its clock on the first frame it is given. That frame is
/// an old one: a second or so of the stream was read while it was being
/// looked into at the connect, and waits in line. Paced from it, at the
/// stream's own rate, the line never gets shorter — a camera on a direct
/// cable came out a second late, for good (KJ's Z CAM, 8 Dec 2026: 1.06 s
/// behind its own HDMI at 25 fps, 0.93 at 30 — twenty-seven frames).
///
/// Here each frame is due the least time after its packet CAME that any
/// has taken of late, and a moment over ([`Self::HOLD`]). Packets are read,
/// and their coming noted, on a thread that never waits (see
/// `stream_receive_thread`): what was in line at the connect all came at
/// once, the last of it the least behind its time, and everything before
/// that is late at once and gone through without a wait.
#[derive(Default)]
struct LivePacer {
    /// When the first packet came: the times below are from it.
    epoch: Option<Instant>,
    /// The least a frame's coming has been after its time on the stream's
    /// clock, of late; and when the last one came.
    lead: Option<(f64, Instant)>,
}

impl LivePacer {
    /// Held in hand over the least: the network's and the decoder's
    /// unevenness on a cable or a good link.
    const HOLD: f64 = 0.05;
    /// The least rises this part of the time gone by, to follow a sender
    /// whose clock runs slower than this Mac's.
    const EASE: f64 = 0.001;
    /// A frame come this far off the least, either way, means the stream's
    /// clock jumped or the line stood: the least is taken afresh.
    const JUMP: f64 = 1.0;
    /// A frame this late with others behind it is not shown: the next is
    /// nearer now.
    const LATE: f64 = 0.08;
    /// …with this many packets and more behind it, that is: fewer are the
    /// sound that comes between two pictures, not a line.
    const IN_LINE: usize = 3;
    /// …but one in so many is, however late: a Mac too slow for the stream
    /// shows what it can — and a stream none of whose pictures can be made
    /// is found out (the check for pictures goes by those shown).
    const SKIPS: u32 = 12;

    /// When the frame at `at` on the stream's clock, whose packet came at
    /// `came`, is due; one without a time, as it comes.
    fn due(&mut self, at: Option<f64>, came: Instant) -> Instant {
        let Some(at) = at else {
            return came;
        };
        let epoch = *self.epoch.get_or_insert(came);
        let since = came.saturating_duration_since(epoch).as_secs_f64();
        let lead = since - at;
        let least = match self.lead {
            Some((least, before)) => {
                let eased =
                    least + Self::EASE * came.saturating_duration_since(before).as_secs_f64();
                if (lead - eased).abs() < Self::JUMP {
                    eased.min(lead)
                } else {
                    lead
                }
            }
            None => lead,
        };
        self.lead = Some((least, came));
        epoch + Duration::from_secs_f64((at + least + Self::HOLD).max(0.0))
    }
}

/// Stream protocol for input receivers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub enum StreamProtocol {
    /// SRT (Secure Reliable Transport) with connection mode.
    Srt { mode: SrtMode },
    /// HLS (HTTP Live Streaming) — reads `.m3u8` manifest.
    Hls,
    /// DASH (Dynamic Adaptive Streaming over HTTP) — reads `.mpd` manifest.
    Dash,
    /// RTMP stream source with connection mode.
    Rtmp { mode: RtmpMode },
}

/// SRT connection mode — listener waits for connections, caller connects out.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
pub enum SrtMode {
    /// Bind to a port and wait for incoming connections.
    Listener,
    /// Connect to a remote SRT endpoint.
    Caller,
}

impl std::fmt::Display for SrtMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SrtMode::Listener => write!(f, "Listener"),
            SrtMode::Caller => write!(f, "Caller"),
        }
    }
}

/// RTMP connection mode: pull from a remote server or listen for incoming pushes.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
pub enum RtmpMode {
    /// Connect to a remote RTMP server and pull the stream.
    Pull,
    /// Listen on a local RTMP port for incoming pushes (e.g. from OBS).
    Listen,
}

impl std::fmt::Display for RtmpMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RtmpMode::Pull => write!(f, "Pull"),
            RtmpMode::Listen => write!(f, "Listen"),
        }
    }
}

#[allow(dead_code)]
struct StreamReceiver {
    url: String,
    protocol: StreamProtocol,
    frame_data: Arc<FrameSlot>,
    /// Pictures shown so far.
    frames: Arc<AtomicU64>,
    audio: Arc<StreamAudio>,
    stop_flag: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    /// Frames are coming off the Mac's media engine.
    hardware: Arc<AtomicBool>,
    /// How long after its packet came the last picture was shown, ms (see
    /// [`StreamManager::delay`]).
    delay_ms: Arc<AtomicU32>,
    /// Why it cannot connect, as the last try said (see
    /// [`StreamManager::problem`]); none while it connects or waits.
    problem: Arc<Mutex<Option<String>>>,
    /// What was last said of it (see [`StreamManager::take_news`]).
    said: Said,
    thread: Option<JoinHandle<()>>,
    width: u32,
    height: u32,
    /// Bits a channel of its picture as it is kept: 8, or the stream's own
    /// (see [`Deep`]). None before its first.
    bits: Option<u32>,
    /// When its last picture was put in its texture.
    last_picture: Option<std::time::Instant>,
}

/// What the operator has been told of a stream input, so each turn is told
/// once.
#[derive(Default)]
struct Said {
    /// It has shown a picture.
    shown: bool,
    /// It was showing, and stopped: its last picture is still up.
    stopped: bool,
    /// The problem last told.
    problem: Option<String>,
}

/// A turn in a stream input's state the operator is to know of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamNews {
    /// It was showing and its sender stopped: its last picture stays up —
    /// the picture is a still one now, however live it looks.
    Stopped { url: String },
    /// It shows again.
    Back { url: String },
    /// It cannot connect, and why (a port something else has, a name that
    /// is not found).
    CannotConnect { url: String, why: String },
}

/// Manages stream input receivers (background decode threads + GPU textures).
/// Handles SRT, HLS, and DASH input protocols.
pub struct StreamManager {
    /// Every receiver made, at the place its layers know it by: one taken
    /// off stays, stopped and emptied (see [`Self::stop_receive`]).
    receivers: Vec<StreamReceiver>,
    /// Each receiver's picture; none once it is taken off.
    textures: Vec<Option<(wgpu::Texture, wgpu::TextureView)>>,
    /// What makes pictures of planes (see [`Deep`]), once one has come.
    planes: Option<crate::renderer::yuv_planes::YuvPlanes>,
    /// Each receiver's planes, while its picture is of more than eight
    /// bits: its texture is then the picture made of them.
    deep: Vec<Option<crate::renderer::yuv_planes::PlanesPicture>>,
}

impl Default for StreamManager {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamManager {
    pub fn new() -> Self {
        // Init ffmpeg once on the main thread before any receiver threads spawn.
        ffmpeg_next::init().ok();
        Self {
            receivers: Vec::new(),
            textures: Vec::new(),
            planes: None,
            deep: Vec::new(),
        }
    }

    /// Start receiving from a stream URL. Spawns a background ffmpeg decode thread.
    /// Returns receiver index on success. If an active receiver for the same URL
    /// already exists, returns its index.
    pub fn start_receive(
        &mut self,
        url: &str,
        protocol: StreamProtocol,
        device: &wgpu::Device,
    ) -> Option<usize> {
        // (As its address says it is read, whatever it was added as: a
        // show saved with a camera's address as an RTMP input too.)
        let protocol = protocol_for(url, protocol);
        // One receiver for an address, while it is in use (not one taken
        // off): its inputs share it — and its sound, its place in the
        // lists, all known by the address.
        if let Some(idx) = self
            .receivers
            .iter()
            .position(|r| r.url == url && !r.stop_flag.load(Ordering::SeqCst))
        {
            let has = &self.receivers[idx].protocol;
            if *has == protocol {
                log::info!("Reusing existing stream receiver {idx} for '{url}'");
            } else {
                // (An input added is refused before it comes to this — see
                // `VardaApp::cmd_add_stream_deck`; a saved show's is not.)
                log::warn!(
                    "Stream '{url}' asked for as {protocol:?} is in the show as {has:?}: its receiver {idx} is used as it is"
                );
            }
            return Some(idx);
        }

        let frame_data: Arc<FrameSlot> = Arc::new(Mutex::new(None));
        let frames = Arc::new(AtomicU64::new(0));
        let audio = Arc::new(StreamAudio::default());
        let stop_flag = Arc::new(AtomicBool::new(false));
        let connected = Arc::new(AtomicBool::new(false));
        let hardware = Arc::new(AtomicBool::new(false));
        let delay_ms = Arc::new(AtomicU32::new(0));
        let problem: Arc<Mutex<Option<String>>> = Arc::default();
        let (width, height) = (1920u32, 1080u32);

        // Until the first picture says its size.
        // Build the full URL with protocol-specific params
        let full_url = match &protocol {
            StreamProtocol::Srt { mode } => build_srt_url(url, *mode),
            // (RTMP's as it is too: that it listens is said to the thread,
            // not written into the address.)
            StreamProtocol::Hls | StreamProtocol::Dash | StreamProtocol::Rtmp { .. } => {
                url.to_string()
            }
        };

        let label = match &protocol {
            StreamProtocol::Srt { .. } => format!("SRT Receive: {url}"),
            StreamProtocol::Hls => format!("HLS Receive: {url}"),
            StreamProtocol::Dash => format!("DASH Receive: {url}"),
            StreamProtocol::Rtmp { .. } => format!("RTMP Receive: {url}"),
        };

        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(&label),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let texture_view = texture.create_view(&wgpu::TextureViewDescriptor::default());

        let frame_clone = Arc::clone(&frame_data);
        let shown_count = Arc::clone(&frames);
        let sound = Arc::clone(&audio);
        let stop_clone = Arc::clone(&stop_flag);
        let connected_clone = Arc::clone(&connected);
        let hardware_clone = Arc::clone(&hardware);
        let delay_clone = Arc::clone(&delay_ms);
        let problem_clone = Arc::clone(&problem);
        // A camera or an encoder sending as it goes; HLS and DASH come a
        // segment at a time, and keep the times they carry.
        // (And a camera read by its address — RTSP, RTP, plain UDP.)
        let live = matches!(protocol, StreamProtocol::Srt { .. } | StreamProtocol::Rtmp { .. })
            || address_is_live(url);
        let listen = protocol
            == StreamProtocol::Rtmp {
                mode: RtmpMode::Listen,
            };
        let url_for_thread = full_url.clone();
        let url_display = url.to_string();

        let thread_name = match &protocol {
            StreamProtocol::Srt { .. } => format!("srt-recv-{url}"),
            StreamProtocol::Hls => format!("hls-recv-{url}"),
            StreamProtocol::Dash => format!("dash-recv-{url}"),
            StreamProtocol::Rtmp { .. } => format!("rtmp-recv-{url}"),
        };

        // (Before its thread starts: its first picture is kept so too.)
        if crate::renderer::yuv_planes::YuvPlanes::supported(device)
            && std::env::var_os("NIDA_STREAM_8BIT").is_none()
        {
            DEEP.store(true, Ordering::Relaxed);
        }

        let thread = std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                let _counted = Counted::new();
                let ended = url_display.clone();
                // (Said when its connection is closed: all it opened is
                // dropped by then.)
                let _said = Ended(ended);
                stream_receive_thread(
                    &url_for_thread,
                    &url_display,
                    &frame_clone,
                    &shown_count,
                    &sound,
                    &stop_clone,
                    &connected_clone,
                    &hardware_clone,
                    &delay_clone,
                    &problem_clone,
                    live,
                    listen,
                );
            })
            .ok();

        if thread.is_none() {
            log::error!("Failed to spawn stream receive thread for '{url}'");
            return None;
        }

        let idx = self.receivers.len();
        self.receivers.push(StreamReceiver {
            url: url.to_string(),
            protocol,
            frame_data,
            frames,
            audio,
            stop_flag,
            connected,
            hardware,
            delay_ms,
            problem,
            said: Said::default(),
            thread,
            width,
            height,
            bits: None,
            last_picture: None,
        });
        self.textures.push(Some((texture, texture_view)));
        self.deep.push(None);

        log::info!("Stream receiver started for '{url}'");
        Some(idx)
    }

    /// Start receiving from an SRT URL (convenience wrapper).
    pub fn start_srt_receive(
        &mut self,
        url: &str,
        mode: SrtMode,
        device: &wgpu::Device,
    ) -> Option<usize> {
        self.start_receive(url, StreamProtocol::Srt { mode }, device)
    }

    /// Start receiving from an RTMP URL (convenience wrapper).
    pub fn start_rtmp_receive(
        &mut self,
        url: &str,
        mode: RtmpMode,
        device: &wgpu::Device,
    ) -> Option<usize> {
        self.start_receive(url, StreamProtocol::Rtmp { mode }, device)
    }

    /// Upload latest frames from all receivers to GPU, at each stream's own
    /// size: its texture is made again when that changes. Gives the
    /// commands that make the pictures of more than eight bits from their
    /// planes (see [`Deep`]), for the caller to submit — none for most.
    #[must_use]
    pub fn update(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) -> Vec<wgpu::CommandBuffer> {
        let mut commands = Vec::new();
        for (i, receiver) in self.receivers.iter_mut().enumerate() {
            // (One taken off has no picture to put anything in.)
            if receiver.stop_flag.load(Ordering::SeqCst) {
                continue;
            }
            let Some(frame) = receiver
                .frame_data
                .try_lock()
                .ok()
                .and_then(|mut guard| guard.take())
            else {
                continue;
            };
            if frame.width == 0 || frame.height == 0 {
                continue;
            }
            if let Some(deep) = frame.deep {
                let size = (frame.width, frame.height);
                let luma = size.0 as usize * size.1 as usize * 2;
                if frame.data.len() < luma {
                    continue;
                }
                let planes = self
                    .planes
                    .get_or_insert_with(|| crate::renderer::yuv_planes::YuvPlanes::new(device));
                if self.deep[i].as_ref().is_none_or(|p| !p.fits(size, deep.chroma)) {
                    log::info!(
                        "Stream '{}' is {}×{}, {} bits kept",
                        receiver.url,
                        size.0,
                        size.1,
                        deep.encoding.depth
                    );
                    let picture = planes.picture(device, &receiver.url, size, deep.chroma);
                    self.textures[i] = Some((picture.texture.clone(), picture.view.clone()));
                    self.deep[i] = Some(picture);
                    (receiver.width, receiver.height) = size;
                }
                let Some(picture) = self.deep[i].as_mut() else {
                    continue;
                };
                let (luma, colour) = frame.data.split_at(luma);
                if let Some(made) = planes.convert(device, queue, picture, luma, colour, deep.encoding)
                {
                    commands.push(made);
                    receiver.bits = Some(deep.encoding.depth);
                    receiver.last_picture = Some(std::time::Instant::now());
                }
                continue;
            }
            let expected = (frame.width * frame.height * 4) as usize;
            if frame.data.len() < expected {
                continue;
            }
            if (frame.width, frame.height) != (receiver.width, receiver.height)
                || self.deep[i].is_some()
            {
                self.deep[i] = None;
                log::info!(
                    "Stream '{}' is {}×{}",
                    receiver.url,
                    frame.width,
                    frame.height
                );
                let texture = stream_texture(device, &receiver.url, frame.width, frame.height);
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                self.textures[i] = Some((texture, view));
                (receiver.width, receiver.height) = (frame.width, frame.height);
            }
            let Some((texture, _)) = self.textures[i].as_ref() else {
                continue;
            };
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &frame.data[..expected],
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(frame.width * 4),
                    rows_per_image: Some(frame.height),
                },
                wgpu::Extent3d {
                    width: frame.width,
                    height: frame.height,
                    depth_or_array_layers: 1,
                },
            );
            receiver.bits = Some(8);
            receiver.last_picture = Some(std::time::Instant::now());
        }
        commands
    }

    /// Bits a channel of receiver `idx`'s picture as Nida keeps it: 8, or
    /// the stream's own ten or twelve (see [`Deep`]). None before its first.
    pub fn bits(&self, idx: usize) -> Option<u32> {
        self.receivers.get(idx)?.bits
    }

    /// Whether receiver `idx` put a new picture in its texture within
    /// `within`: a listener waiting for its sender has none.
    pub fn receiving(&self, idx: usize, within: std::time::Duration) -> bool {
        self.receivers
            .get(idx)
            .and_then(|r| r.last_picture)
            .is_some_and(|at| at.elapsed() <= within)
    }

    pub fn texture_view(&self, idx: usize) -> Option<&wgpu::TextureView> {
        self.textures.get(idx)?.as_ref().map(|(_, v)| v)
    }

    pub fn receiver_dimensions(&self, idx: usize) -> Option<(u32, u32)> {
        self.receivers.get(idx).map(|r| (r.width, r.height))
    }

    /// Whether the receiver at `idx` has successfully connected and received a frame.
    /// Whether receiver `idx` is decoding on the Mac's media engine.
    pub fn is_hardware_decode(&self, idx: usize) -> bool {
        self.receivers
            .get(idx)
            .is_some_and(|r| r.hardware.load(Ordering::Relaxed))
    }

    /// A receiver's sound: (sample rate, channels, generation), once some
    /// has come.
    pub fn audio_format(&self, idx: usize) -> Option<(u32, u16, u32)> {
        self.receivers.get(idx)?.audio.format()
    }

    /// Send a receiver's sound to `sink` from now on, as interleaved frames
    /// in its [`Self::audio_format`]. Dropped when the format changes.
    pub fn set_audio_sink(
        &self,
        idx: usize,
        sink: crossbeam_channel::Sender<crate::audio::PcmChunk>,
    ) {
        // (Not one taken off: nothing would ever send into it.)
        if let Some(receiver) = self.receivers.get(idx).filter(|_| !self.taken_off(idx)) {
            if let Ok(mut slot) = receiver.audio.sink.lock() {
                *slot = Some(sink);
            }
        }
    }

    /// Why receiver `idx` cannot connect, as its last try said: a port
    /// something else has, a host not found. None while it connects, waits
    /// for its sender or shows.
    pub fn problem(&self, idx: usize) -> Option<String> {
        self.receivers
            .get(idx)
            .and_then(|r| r.problem.lock().ok()?.clone())
    }

    /// How long receiver `idx` has shown no new picture, once it had shown
    /// one and its sender stopped: its last picture is still up. None while
    /// it shows, and before its first.
    pub fn quiet(&self, idx: usize) -> Option<Duration> {
        let receiver = self.receivers.get(idx)?;
        if receiver.connected.load(Ordering::SeqCst) {
            return None;
        }
        receiver.last_picture.map(|at| at.elapsed())
    }

    /// The turns in the stream inputs' states since this was last asked,
    /// each told once: one that was showing and stopped, one back, one that
    /// cannot connect and why. Asked once a frame.
    pub fn take_news(&mut self) -> Vec<StreamNews> {
        let mut news = Vec::new();
        for receiver in &mut self.receivers {
            if receiver.stop_flag.load(Ordering::SeqCst) {
                continue;
            }
            let url = || receiver.url.clone();
            let connected = receiver.connected.load(Ordering::SeqCst);
            if connected {
                if receiver.said.stopped {
                    news.push(StreamNews::Back { url: url() });
                }
                receiver.said = Said {
                    shown: true,
                    ..Said::default()
                };
                continue;
            }
            // (Shown: a picture of it is up — whether or not it was seen
            // connected here between its coming and its going.)
            if receiver.last_picture.is_some() {
                receiver.said.shown = true;
            }
            if receiver.said.shown && !receiver.said.stopped {
                receiver.said.stopped = true;
                news.push(StreamNews::Stopped { url: url() });
            }
            let problem = receiver.problem.lock().ok().and_then(|p| p.clone());
            if problem.is_some() && problem != receiver.said.problem {
                news.push(StreamNews::CannotConnect {
                    url: url(),
                    why: problem.clone().unwrap_or_default(),
                });
            }
            if problem.is_some() {
                receiver.said.problem = problem;
            }
        }
        news
    }

    /// How long after it came off the network receiver `idx`'s last picture
    /// was shown — what Nida itself adds to the stream's own delay: the
    /// decoding and the moment held in hand. `None` while it shows none.
    /// From the reading of its packet on: what the sender, the link and
    /// SRT's own buffer hold it is not in it.
    pub fn delay(&self, idx: usize) -> Option<Duration> {
        let receiver = self.receivers.get(idx)?;
        self.is_connected(idx).then(|| {
            Duration::from_millis(u64::from(receiver.delay_ms.load(Ordering::Relaxed)))
        })
    }

    /// (Not one told to stop — an input taken off — whose thread may have
    /// ended with its mark still up.)
    pub fn is_connected(&self, idx: usize) -> bool {
        self.receivers.get(idx).is_some_and(|r| {
            r.connected.load(Ordering::SeqCst) && !r.stop_flag.load(Ordering::SeqCst)
        })
    }

    /// Number of receivers made so far — those taken off since among them
    /// (see [`Self::taken_off`]): a receiver keeps its place.
    pub fn receiver_count(&self) -> usize {
        self.receivers.len()
    }

    /// How `url` is read in the show now — by the receiver its inputs
    /// share; None when no input of it is in the show.
    pub fn in_use_as(&self, url: &str) -> Option<&StreamProtocol> {
        self.receivers
            .iter()
            .find(|r| r.url == url && !r.stop_flag.load(Ordering::SeqCst))
            .map(|r| &r.protocol)
    }

    /// Whether receiver `idx` was taken off (see [`Self::stop_receive`]):
    /// its input is gone from the show, and it is no stream of the show's
    /// any more.
    pub fn taken_off(&self, idx: usize) -> bool {
        self.receivers
            .get(idx)
            .is_some_and(|r| r.stop_flag.load(Ordering::SeqCst))
    }

    /// Get URL of receiver at index.
    pub fn receiver_url(&self, idx: usize) -> Option<&str> {
        self.receivers.get(idx).map(|r| r.url.as_str())
    }

    /// Get protocol of receiver at index.
    pub fn receiver_protocol(&self, idx: usize) -> Option<&StreamProtocol> {
        self.receivers.get(idx).map(|r| &r.protocol)
    }

    /// Whether the receiver at `idx` listens for its stream — a sender
    /// pushes it here — rather than calls out for it or pulls it. What an
    /// input made on it says of itself (`Deck::listens`): the inputs of one
    /// address share a receiver, so it is the receiver's way that is true,
    /// not the one asked for when the input was made (Codex).
    pub fn receiver_listens(&self, idx: usize) -> bool {
        matches!(
            self.receiver_protocol(idx),
            Some(
                StreamProtocol::Srt {
                    mode: SrtMode::Listener
                } | StreamProtocol::Rtmp {
                    mode: RtmpMode::Listen
                }
            )
        )
    }

    /// Get SRT mode of receiver at index (convenience for SRT receivers).
    pub fn receiver_mode(&self, idx: usize) -> Option<SrtMode> {
        self.receivers.get(idx).and_then(|r| match &r.protocol {
            StreamProtocol::Srt { mode } => Some(*mode),
            _ => None,
        })
    }

    /// Get RTMP mode of receiver at index (convenience for RTMP receivers).
    pub fn receiver_rtmp_mode(&self, idx: usize) -> Option<RtmpMode> {
        self.receivers.get(idx).and_then(|r| match &r.protocol {
            StreamProtocol::Rtmp { mode } => Some(*mode),
            _ => None,
        })
    }

    /// Take receiver `idx` off: its input is gone from the show. Its thread
    /// is told to stop and closes its connection; its picture, its planes,
    /// the frame it had in hand and its sound's way to the mixer are let go
    /// of here — tens of megabytes for a 1080 stream, some 170 for a 4K one,
    /// that an input taken off and added again left held each time (five
    /// times: 192 → 472 MB, on the mini, 9 Dec 2026). The receiver keeps its
    /// place, stopped: others are known by theirs.
    pub fn stop_receive(&mut self, idx: usize) {
        let Some(r) = self.receivers.get_mut(idx) else {
            return;
        };
        if r.stop_flag.swap(true, Ordering::SeqCst) {
            return;
        }
        // Don't join — the thread may be blocked in ffmpeg I/O.
        // The interrupt callback will cause ffmpeg to abort, and
        // the thread holds only Arc clones so it's safe to detach.
        drop(r.thread.take());
        // (New ones, not these emptied: the thread may be putting a frame
        // in its own as this runs, and that goes when the thread does.)
        r.frame_data = Arc::default();
        r.audio = Arc::default();
        r.problem = Arc::default();
        r.said = Said::default();
        r.bits = None;
        r.last_picture = None;
        if let Some(texture) = self.textures.get_mut(idx) {
            *texture = None;
        }
        if let Some(deep) = self.deep.get_mut(idx) {
            *deep = None;
        }
        log::info!("Stream receiver taken off: '{}'", r.url);
    }
}

/// A stream's texture, `width` × `height`.
fn stream_texture(device: &wgpu::Device, label: &str, width: u32, height: u32) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

impl StreamManager {
    /// Tell every receiver to stop: each breaks off what it waits in and
    /// closes its connection (see [`ended_within`] to wait for them).
    pub fn stop_all(&mut self) {
        for r in &mut self.receivers {
            r.stop_flag.store(true, Ordering::SeqCst);
        }
    }
}

impl Drop for StreamManager {
    fn drop(&mut self) {
        self.stop_all();
    }
}

/// Whether an address read as it is (the "HLS" kind: any address ffmpeg
/// reads) is a camera or encoder sending as it goes — RTSP, RTP, UDP — to
/// be shown as it comes (see [`LivePacer`]), not a stream of segments.
fn address_is_live(url: &str) -> bool {
    matches!(
        scheme_of(url).as_str(),
        "rtsp" | "rtsps" | "rtp" | "udp" | "srt" | "rtmp" | "rtmps"
    )
}

/// How `url`, asked for as `asked`, is read: as asked — unless it is asked
/// for as SRT or as RTMP and its own scheme says it is plainly something
/// else. Then it is read by its address, as an address typed in the RTSP
/// or HLS tab is (the "HLS" kind: whatever ffmpeg reads there).
///
/// KJ, 9 Dec 2026, added his camera's `rtsp://` address in the RTMP tab,
/// set to Listen as it comes: an RTMP input that listened for a push to an
/// RTSP address — the camera answered 404, for ever. So: `rtsp://`,
/// `rtsps://`, `rtp://`, `udp://` and `http(s)://` are never SRT or RTMP,
/// an `rtmp://` address is not SRT, an `srt://` one not RTMP.
///
/// Nothing else is changed — a show's addresses are read as they were: an
/// address asked for by its address stays so whatever its scheme (an
/// `srt://` one with its own `mode=` among them), and one with no scheme,
/// or one this does not know, stays as asked.
pub fn protocol_for(url: &str, asked: StreamProtocol) -> StreamProtocol {
    let scheme = scheme_of(url);
    let rtmp = matches!(
        scheme.as_str(),
        "rtmp" | "rtmps" | "rtmpt" | "rtmpe" | "rtmpte" | "rtmpts"
    );
    let another = match asked {
        StreamProtocol::Hls | StreamProtocol::Dash => false,
        _ if matches!(scheme.as_str(), "rtsp" | "rtsps" | "rtp" | "udp" | "http" | "https") => true,
        StreamProtocol::Srt { .. } => rtmp,
        StreamProtocol::Rtmp { .. } => scheme == "srt",
    };
    if another {
        StreamProtocol::Hls
    } else {
        asked
    }
}

/// An address's scheme, in small letters; empty for a path.
fn scheme_of(url: &str) -> String {
    url.split_once("://")
        .map(|(scheme, _)| scheme.to_ascii_lowercase())
        .unwrap_or_default()
}

/// Whether an address is an RTSP camera's.
pub fn is_rtsp(url: &str) -> bool {
    matches!(scheme_of(url).as_str(), "rtsp" | "rtsps")
}

/// An RTSP address without Nida's own mark at its end (`#udp`, `#tcp`),
/// and whether the mark asked for UDP.
pub fn rtsp_unmarked(url: &str) -> (&str, bool) {
    for (mark, udp) in [("#udp", true), ("#tcp", false)] {
        // (An address's last letters may be of more than a byte each: what
        // is not there to be cut is no mark.)
        let Some(at) = url.len().checked_sub(mark.len()) else {
            continue;
        };
        if url.get(at..).is_some_and(|end| end.eq_ignore_ascii_case(mark)) {
            return (&url[..at], udp);
        }
    }
    (url, false)
}

/// The address ffmpeg is given for `url`, and what it is opened with.
///
/// RTSP — a camera's own stream (KJ's Z CAM, 8 Dec 2026: "i need zcam as
/// proper 4k input with lowest latency") — is read over TCP: nothing lost,
/// no picture torn by a dropped packet on a busy network. `#udp` at the
/// address's very end asks for UDP instead (a frame or so sooner on a
/// quiet wire); it is Nida's own mark, taken off before the camera is
/// called (a `#` anywhere else is the address's own). RTSP over TLS is
/// TCP whatever is asked. Its scheme goes to ffmpeg in small letters,
/// which is how ffmpeg knows it; and a camera that takes the call and then
/// says nothing is given five seconds, not for ever (nothing has been
/// read yet for the stall watch to time).
fn how_to_open(url: &str, listen: bool) -> (String, ffmpeg_next::Dictionary<'static>) {
    let mut options = ffmpeg_next::Dictionary::new();
    if is_rtsp(url) {
        let (address, udp) = rtsp_unmarked(url);
        let scheme = scheme_of(address);
        let rest = address.split_once("://").map_or("", |(_, rest)| rest);
        options.set(
            "rtsp_transport",
            if udp && scheme == "rtsp" { "udp" } else { "tcp" },
        );
        // (Microseconds.)
        options.set("timeout", "5000000");
        let probe = LIVE_PROBE.load(Ordering::Relaxed);
        if probe > 0 {
            options.set("probesize", &probe.to_string());
            options.set("analyzeduration", &probe.to_string());
        }
        return (format!("{scheme}://{rest}"), options);
    }
    // (A shorter look at a live stream, when one is set: see `LIVE_PROBE`.)
    let probe = LIVE_PROBE.load(Ordering::Relaxed);
    if probe > 0 && address_is_live(url) {
        options.set("probesize", &probe.to_string());
        options.set("analyzeduration", &probe.to_string());
    }
    // RTMP that listens (see [`RtmpWay`]): ffmpeg's RTMP takes `listen` as
    // an option; the address goes as it was typed.
    let mut address = url.to_string();
    if listen {
        options.set("listen", "1");
        // (Microseconds.) Whoever calls is given five seconds to say
        // something: the listening ends with the first call taken, and a
        // connection that then says nothing — a port scan, a browser —
        // would keep the encoder out for as long as it stayed. The wait
        // for a call has no end of its own.
        options.set("rw_timeout", "5000000");
    }
    // Its scheme in small letters, which is how ffmpeg knows it (`SRT://`
    // was no protocol to it) — where it is a scheme: letters, digits and
    // `+ - .` after a letter, not whatever stands before a `://` further
    // in (a path's, or a `data:` address's own text).
    if let Some((scheme, rest)) = address.split_once("://") {
        let named = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        if named && scheme.bytes().any(|b| b.is_ascii_uppercase()) {
            address = format!("{}://{rest}", scheme.to_ascii_lowercase());
        }
    }
    (address, options)
}

/// How an RTMP input set to Listen is opened at a try.
///
/// Until 9 Dec 2026 such an input never listened: Nida wrote `listen=1`
/// into its address, which ffmpeg's RTMP reads as part of the stream's
/// name — and CALLS the address (`rtmp://0.0.0.0:1935/live/stream
/// connection failed: Connection refused`, every ten seconds, KJ's log).
/// But the tab comes set to Listen, and a server's address typed under it
/// was therefore pulled from, and showed (most servers drop the
/// `?listen=1`): on another machine, or an RTMP server on this Mac. Those
/// shows are to go on showing. So:
///
/// - it is CALLED first, with the mark, exactly as before;
/// - when nobody is there to take the call (connection refused) and the
///   address names no host (see [`rtmp_can_listen`]: `0.0.0.0`, as the
///   tab comes), it LISTENS — what the mode says, and what never worked;
/// - and whichever of the two first brings its stream is how it stays for
///   as long as the input lives: one that pulled from a server here does
///   not take the server's port while the server restarts, one pushed to
///   does not go calling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RtmpWay {
    /// Called with `listen=1` in its address, as every build before did.
    Called,
    /// Listened on, for an encoder to push to.
    Listened,
}

impl RtmpWay {
    /// The way of this try: `settled` once a way has brought its stream;
    /// `refused` when the try before this one was a call nobody took, on
    /// an address that can be listened on.
    fn of_try(settled: Option<Self>, refused: bool) -> Self {
        match settled {
            Some(way) => way,
            None if refused => Self::Listened,
            None => Self::Called,
        }
    }
}

/// An RTMP address as every build before 9 Dec 2026 gave ffmpeg one set to
/// Listen: `listen=1` written into it (see [`RtmpWay`]).
fn listen_marked(url: &str) -> String {
    format!("{url}{}listen=1", if url.contains('?') { '&' } else { '?' })
}

/// Whether an RTMP input set to Listen can listen on `url`: plain
/// `rtmp://` (ffmpeg's RTMP listens on no other) at an address that names
/// no host — none at all (`rtmp://:1935/…`) or all zeros
/// (`rtmp://0.0.0.0:1935/live/stream`, as the tab comes).
///
/// An address that NAMES a host — a server's, `localhost`, this Mac's own
/// — is one to call, and set to Listen it always was called: pulled from,
/// where a server answers there. That is left exactly so (see
/// [`RtmpWay`]): listening there too would take the port of a server on
/// this Mac started after Nida.
pub fn rtmp_can_listen(url: &str) -> bool {
    if scheme_of(url) != "rtmp" {
        return false;
    }
    let rest = url.split_once("://").map_or("", |(_, rest)| rest);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    // (Its port off: after the last colon, unless that is inside an IPv6
    // address's brackets.)
    let host = match host.rsplit_once(':') {
        Some((name, port)) if !port.contains(']') => name,
        _ => host,
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.is_empty()
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_unspecified())
}

/// How much of a live stream is read to find out what it carries, in bytes
/// — and for how long at the most, in microseconds. 0: as ffmpeg comes
/// (five megabytes, five seconds), which is what Nida uses.
///
/// A shorter look was tried and measured (9 Dec 2026, the test
/// `probe_at_the_connect_of_a_live_stream`): the Z CAM's stream, with a
/// part ffmpeg cannot name beside its HEVC and AAC, is read for the whole
/// five megabytes before its first picture — three seconds at 14 Mbit/s,
/// each time it connects. But a megabyte's look at a stream joined in the
/// middle of a four-second GOP ends before the next key frame, the picture
/// with no size yet: with pictures given to the decoder from the first
/// packet on, NO picture ever came. Since a connection's first key frame
/// is waited for (`KEY_AWAITED`) the same test shows its pictures either
/// way, at the key frame — one stream, one decoder; not enough to change
/// what every live input is opened with. So the look stays ffmpeg's. What
/// it reads meanwhile is gone through, not shown late (see [`LivePacer`]):
/// the cost is the wait for the first picture, not delay.
static LIVE_PROBE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Build an SRT URL with mode query parameter.
fn build_srt_url(url: &str, mode: SrtMode) -> String {
    let mode_str = match mode {
        SrtMode::Listener => "listener",
        SrtMode::Caller => "caller",
    };
    if url.contains('?') {
        format!("{url}&mode={mode_str}")
    } else {
        format!("{url}?mode={mode_str}")
    }
}

/// Background thread: decode stream via `ffmpeg_next` into RGBA frames at
/// the stream's own size, shown at the times they carry.
/// Protocol-agnostic — ffmpeg handles SRT, HLS, DASH, and RTMP URLs natively.
// `decoder` (the ffmpeg decoder) and `decoded` (the frame it produced) are both
// the clearest names for what they hold; renaming either would obscure the code.
// Each reference is a distinct channel to the render thread or the mixer,
// with no shared invariant that a struct would express.
#[allow(
    clippy::similar_names,
    clippy::too_many_lines,
    clippy::too_many_arguments
)]
fn stream_receive_thread(
    url: &str,
    url_display: &str,
    frame_data: &FrameSlot,
    frames: &AtomicU64,
    audio: &StreamAudio,
    stop_flag: &Arc<AtomicBool>,
    connected: &AtomicBool,
    hardware: &AtomicBool,
    delay_ms: &AtomicU32,
    problem: &Arc<Mutex<Option<String>>>,
    live: bool,
    // RTMP, waiting for an encoder to push to it.
    listen: bool,
) {
    const MIN_BACKOFF_MS: u64 = 500;
    /// Packets read and not yet decoded, at the most: some seconds of a
    /// stream, as they came — a few megabytes — before the reading waits.
    const PACKETS_HELD: usize = 512;
    const MAX_BACKOFF_MS: u64 = 10_000;
    const MAX_CONSECUTIVE_ERRORS: u32 = 50;
    /// Not reading: connecting, which waits as long as it must (a listener
    /// waits for its sender).
    const NOT_READING: u64 = u64::MAX;

    log::info!("Stream receive thread starting for '{url_display}'");

    // Exponential backoff: starts at 500ms, caps at 10s, resets on successful frame
    let mut backoff_ms: u64 = 500;
    // An RTMP input set to Listen (see [`RtmpWay`]): the way that brought
    // its stream, once one has; and that the call just tried was taken by
    // nobody, so that this try listens.
    let mut rtmp_settled: Option<RtmpWay> = None;
    let mut call_refused = false;
    // Decode on the media engine until it fails on this stream once; after
    // that, software for good.
    let mut use_hardware = crate::video::hwdecode::wanted();
    // HLS/DASH segments can have multi-second gaps; use a longer timeout
    // (Not a camera's own stream with such a name in its address.)
    let is_segment_protocol = !live
        && (url.contains(".m3u8")
            || url.contains(".mpd")
            || url.starts_with("http://")
            || url.starts_with("https://"));
    let stall_timeout = if is_segment_protocol {
        Duration::from_secs(15)
    } else {
        Duration::from_secs(5)
    };
    // When the thread last came back from a read, in ms from `epoch`. A read
    // that blocks longer than the stall timeout — a connection dead without
    // closing — is interrupted, and the stream connected again.
    let epoch = Instant::now();
    let last_read = Arc::new(AtomicU64::new(NOT_READING));
    let now_ms = move || u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX - 1);
    let stall_ms = u64::try_from(stall_timeout.as_millis()).unwrap_or(u64::MAX);

    loop {
        if stop_flag.load(Ordering::SeqCst) {
            return;
        }
        last_read.store(NOT_READING, Ordering::SeqCst);

        let stop_for_interrupt = Arc::clone(stop_flag);
        let read_for_interrupt = Arc::clone(&last_read);
        // This connection is over: its reading thread is to end.
        let over = Arc::new(AtomicBool::new(false));
        let over_for_interrupt = Arc::clone(&over);
        // A try that has lasted this long is no failing one: a listener
        // waiting for its sender. What the try before it failed of (a port
        // then taken) is no longer why it shows nothing.
        let trying_since = Instant::now();
        let problem_for_interrupt = Arc::clone(problem);
        let mut waiting = false;
        // (None for every input but an RTMP one set to Listen.)
        let rtmp_way =
            listen.then(|| RtmpWay::of_try(rtmp_settled, std::mem::take(&mut call_refused)));
        let setup_result = (|| -> Option<_> {
            let (address, options) = match rtmp_way {
                None => how_to_open(url, false),
                Some(RtmpWay::Called) => how_to_open(&listen_marked(url), false),
                Some(RtmpWay::Listened) => how_to_open(url, true),
            };
            let ctx = match ffmpeg_next::format::input_with_interrupt_and_dictionary(address.as_str(), move || {
                if !waiting && trying_since.elapsed() > WAITING_AFTER {
                    waiting = true;
                    if let Ok(mut why) = problem_for_interrupt.lock() {
                        *why = None;
                    }
                }
                let at = read_for_interrupt.load(Ordering::SeqCst);
                stop_for_interrupt.load(Ordering::SeqCst)
                    || over_for_interrupt.load(Ordering::SeqCst)
                    || (at != NOT_READING && now_ms().saturating_sub(at) > stall_ms)
            }, options) {
                Ok(c) => c,
                Err(e) => {
                    // A call nobody took, to an address of this Mac's:
                    // nothing wrong — it is listened on, at once.
                    if rtmp_way == Some(RtmpWay::Called)
                        && rtmp_settled.is_none()
                        && matches!(e, ffmpeg_next::Error::Other { errno } if errno == libc::ECONNREFUSED)
                        && !stop_flag.load(Ordering::SeqCst)
                        && rtmp_can_listen(url)
                    {
                        log::info!("Stream '{url_display}': nobody serves it there — listening for a push");
                        call_refused = true;
                        return None;
                    }
                    log::warn!(
                        "Stream '{url_display}' connection failed: {e}, retrying in {backoff_ms}ms..."
                    );
                    // (Not the giving up of a wait broken off on purpose.)
                    if !stop_flag.load(Ordering::SeqCst) {
                        if let Ok(mut why) = problem.lock() {
                            *why = Some(e.to_string());
                        }
                    }
                    return None;
                }
            };
            if let Ok(mut why) = problem.lock() {
                *why = None;
            }

            let stream_idx = ctx
                .streams()
                .best(ffmpeg_next::media::Type::Video)
                .map(|s| s.index())
                .or_else(|| {
                    log::warn!(
                        "Stream '{url_display}': no video stream found, retrying in {backoff_ms}ms..."
                    );
                    None
                })?;

            let stream = ctx.stream(stream_idx).or_else(|| {
                log::warn!(
                    "Stream '{url_display}': stream index {stream_idx} not found, retrying in {backoff_ms}ms..."
                );
                None
            })?;
            // A copy of its own: the stream's are the demuxer's, which the
            // reading thread has from here on (and may change under a
            // decoder being opened again — a segment of another codec).
            let codec_params = stream.parameters().clone();
            let tb = stream.time_base();
            let time_base = f64::from(tb.numerator()) / f64::from(tb.denominator().max(1));
            let decoder = open_decoder(&codec_params, &mut use_hardware)
                .map_err(|e| {
                    log::warn!(
                        "Stream '{url_display}': failed to create video decoder: {e}, retrying in {backoff_ms}ms..."
                    );
                })
                .ok()?;
            Some((ctx, stream_idx, codec_params, time_base, decoder))
        })();

        let Some((input_ctx, stream_idx, codec_params, time_base, mut decoder)) = setup_result
        else {
            connected.store(false, Ordering::SeqCst);
            // (A call nobody took: it listens, with no wait between.)
            if call_refused {
                continue;
            }
            wait_to_retry(stop_flag, backoff_ms);
            backoff_ms = (backoff_ms * 2).min(MAX_BACKOFF_MS);
            continue;
        };

        log::info!("Stream '{url_display}' connected, decoding video");
        // (The way that brought an RTMP Listen input its stream is its way
        // from now on.)
        if rtmp_settled.is_none() {
            rtmp_settled = rtmp_way;
        }
        // Its sound, read in step with the pictures (the pictures' pacing
        // paces the reading), for the mixer.
        let mut sound = SoundDecoder::open(&input_ctx);
        // The scaler, and what it was built for; rebuilt only when frames change.
        let mut scaler: Option<(
            (u32, u32, ffmpeg_next::format::Pixel),
            ffmpeg_next::software::scaling::Context,
        )> = None;
        let mut yuv = crate::video::yuv::YuvSetup::default();
        let mut pacer = Pacer::default();
        let mut live_pacer = LivePacer::default();
        let mut skipped = 0_u32;
        let mut decoded = ffmpeg_next::frame::Video::empty();
        let mut engine_frame = ffmpeg_next::frame::Video::empty();
        let mut rgb_frame = ffmpeg_next::frame::Video::empty();

        let mut last_frame_time = Instant::now();
        let mut consecutive_errors: u32 = 0;
        // (A live stream's: a stream of segments begins each at one, and
        // is decoded as it comes, as ever.)
        let mut awaiting_key = live.then(Instant::now);
        // A picture of this connection has been shown.
        let mut pictured = false;
        last_read.store(now_ms(), Ordering::SeqCst);

        // The packets are read on a thread of their own, which notes when
        // each came and never waits but for the network: here they are
        // decoded and shown at their times. (Read here, between the waits,
        // nothing told a packet just come from one long in line: see
        // `LivePacer`.)
        let (packets_tx, packets) =
            crossbeam_channel::bounded::<(usize, ffmpeg_next::Packet, Instant)>(PACKETS_HELD);
        let reading = Reading {
            over: Arc::clone(&over),
            packets: Some(packets),
            thread: std::thread::Builder::new()
                .name("stream-read".into())
                .spawn({
                    let last_read = Arc::clone(&last_read);
                    move || {
                        let mut input_ctx = input_ctx;
                        for (stream, packet) in input_ctx.packets() {
                            if packets_tx
                                .send((stream.index(), packet, Instant::now()))
                                .is_err()
                            {
                                break;
                            }
                            // (The wait to hand it over was not a stalled
                            // read.)
                            last_read.store(now_ms(), Ordering::SeqCst);
                        }
                    }
                })
                .ok(),
        };
        if reading.thread.is_none() {
            log::warn!("Stream '{url_display}': no thread to read it on, retrying");
        }

        let Some(packets) = reading.packets.as_ref() else {
            continue;
        };
        for (index, packet, came) in packets {
            if stop_flag.load(Ordering::SeqCst) {
                return;
            }
            // Packets but no pictures for a while: the demuxer is likely
            // stuck (e.g. HLS segments deleted), or the sender's pictures
            // have stopped while its sound goes on. Connected again —
            // looked at with every packet, a sound packet too (looked at
            // only after a picture's, sound alone kept a frozen picture up
            // with no word of it).
            if last_frame_time.elapsed() > stall_timeout {
                log::warn!(
                    "Stream '{}': no frames for {:.1}s, reconnecting",
                    url_display,
                    last_frame_time.elapsed().as_secs_f32()
                );
                break;
            }
            if let Some(sound) = sound.as_mut().filter(|s| s.stream == index) {
                // The sound of pictures not shown — the line gone through
                // at the connect — is not heard either: a second of it
                // handed to the mixer at once is no sound to keep.
                // Nor is sound heard before the connection's first
                // picture is up: over the last one of the connection
                // before it, still shown, it would be new sound on an old
                // picture.
                sound.decode(&packet, audio, skipped == 0 && pictured);
                continue;
            }
            if index != stream_idx {
                continue;
            }

            // Come into the middle of a GOP, the pictures before its next
            // key frame are not given to the decoder: they cannot be made,
            // and the media engine, refusing five of them, was given up
            // for software for as long as the input lived (a camera called
            // again mid-GOP decoded on the CPU from then on). Not for
            // ever: a stream with no key frames marked is decoded as it
            // comes after three seconds, as before.
            if let Some(since) = awaiting_key {
                if packet.is_key() || since.elapsed() > KEY_AWAITED {
                    awaiting_key = None;
                } else {
                    continue;
                }
            }
            if decoder.send_packet(&packet).is_err() {
                consecutive_errors += 1;
                // The media engine refusing a stream: software at once, in
                // place — not after a reconnect.
                if use_hardware && consecutive_errors >= 5 {
                    log::warn!("Stream '{url_display}': retrying with software decoding");
                    use_hardware = false;
                    if let Ok(d) = open_decoder(&codec_params, &mut use_hardware) {
                        decoder = d;
                        consecutive_errors = 0;
                    }
                    continue;
                }
                if consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                    log::warn!(
                        "Stream '{url_display}': {consecutive_errors} consecutive decode errors, reconnecting"
                    );
                    break;
                }
                continue;
            }
            consecutive_errors = 0;

            while decoder.receive_frame(&mut decoded).is_ok() {
                if stop_flag.load(Ordering::SeqCst) {
                    return;
                }
                let at = decoded.timestamp().map(|t| t as f64 * time_base);
                // When it is to show. A live stream's frame long past its
                // time, with more come since, is not shown — nor made into
                // a picture: what was in line is gone through at the speed
                // of the decoder.
                let now = Instant::now();
                let mut wait = if live {
                    let due = live_pacer.due(at, came);
                    let late = now.saturating_duration_since(due).as_secs_f64();
                    // (More than a packet or two of sound: a line.)
                    if late > LivePacer::LATE
                        && packets.len() > LivePacer::IN_LINE
                        && skipped < LivePacer::SKIPS
                    {
                        skipped += 1;
                        continue;
                    }
                    due.saturating_duration_since(now)
                } else {
                    pacer.wait(at, now)
                };
                skipped = 0;

                // Off the media engine: copy to memory for the conversion.
                let on_engine = crate::video::hwdecode::on_engine(&decoded);
                if on_engine {
                    if let Err(e) = crate::video::hwdecode::to_memory(&decoded, &mut engine_frame) {
                        log::warn!("Stream '{url_display}': {e}; retrying with software decoding");
                        use_hardware = false;
                        if let Ok(d) = open_decoder(&codec_params, &mut use_hardware) {
                            decoder = d;
                        }
                        break;
                    }
                }
                hardware.store(on_engine, Ordering::Relaxed);
                let source = if on_engine { &engine_frame } else { &decoded };

                // A picture of more than eight bits is kept at its bits: its
                // planes go as they are, for the GPU to make the picture of.
                let deep = if DEEP.load(Ordering::Relaxed) {
                    deep_frame(source)
                } else {
                    None
                };
                let frame = if let Some(frame) = deep {
                    frame
                } else {
                // Rebuild the scaler when the incoming frames change shape or
                // format. The picture keeps its size, up to `MAX_SIZE`.
                let input = (source.width(), source.height(), source.format());
                if scaler.as_ref().is_none_or(|(built, _)| *built != input) {
                    let (w, h) = crate::screen_capture::resample::fit_within(
                        input.0, input.1, MAX_SIZE.0, MAX_SIZE.1,
                    );
                    scaler = ffmpeg_next::software::scaling::Context::get(
                        input.2,
                        input.0,
                        input.1,
                        ffmpeg_next::format::Pixel::RGBA,
                        w,
                        h,
                        crate::video::yuv::rgba_flags(),
                    )
                    .ok()
                    .map(|sws| (input, sws));
                    yuv.reset();
                    // The frame it fills is made anew with it: one kept
                    // from another size is refused by every run after
                    // ("output changed"), and the last picture stayed up.
                    rgb_frame = ffmpeg_next::frame::Video::empty();
                }
                let Some((_, sws)) = scaler.as_mut() else {
                    continue;
                };
                yuv.apply(sws, source);
                if sws.run(source, &mut rgb_frame).is_err() {
                    continue;
                }
                let Some(frame) = packed_rgba(&rgb_frame) else {
                    continue;
                };
                frame
                };

                // Shown at its time (less what making the picture took).
                wait = wait.saturating_sub(now.elapsed());
                while !wait.is_zero() {
                    if stop_flag.load(Ordering::SeqCst) {
                        return;
                    }
                    let step = wait.min(Duration::from_millis(20));
                    std::thread::sleep(step);
                    wait -= step;
                }
                let (width, height) = (frame.width, frame.height);
                // Connected before its picture is there to be taken: taken
                // first, a look between the two found a picture up and
                // nothing connected — "stopped sending", then "back".
                let first = !connected.swap(true, Ordering::SeqCst);
                pictured = true;
                if let Ok(mut guard) = frame_data.lock() {
                    *guard = Some(frame);
                }
                frames.fetch_add(1, Ordering::Relaxed);
                delay_ms.store(
                    u32::try_from(came.elapsed().as_millis()).unwrap_or(u32::MAX),
                    Ordering::Relaxed,
                );
                last_frame_time = Instant::now();
                // Reset backoff on successful frame delivery
                backoff_ms = MIN_BACKOFF_MS;
                if first {
                    log::info!("Stream '{url_display}' first frame received ({width}x{height})");
                }
            }

        }
        // The reading ends with the connection (see `Reading`).
        drop(reading);

        log::warn!("Stream '{url_display}' ended, reconnecting in {backoff_ms}ms...");
        connected.store(false, Ordering::SeqCst);
        wait_to_retry(stop_flag, backoff_ms);
        backoff_ms = (backoff_ms * 2).min(MAX_BACKOFF_MS);
    }
}

/// A connection's reading thread (see `stream_receive_thread`): told the
/// connection is over, and waited for, when this goes — however the
/// decoding left off.
struct Reading {
    over: Arc<AtomicBool>,
    /// The packets read, each with its stream and when it came.
    packets: Option<crossbeam_channel::Receiver<(usize, ffmpeg_next::Packet, Instant)>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Reading {
    fn drop(&mut self) {
        // A read that waits is broken off, and nothing takes its packets
        // any more (a thread waiting to hand one over is let go) — then it
        // is waited for.
        self.over.store(true, Ordering::SeqCst);
        self.packets = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// How long a connection's first key frame is waited for before its
/// pictures are given to the decoder as they come.
const KEY_AWAITED: Duration = Duration::from_secs(3);

/// How long into a try to connect it is taken as waiting, not failing (an
/// SRT caller's connect gives up after three seconds).
const WAITING_AFTER: Duration = Duration::from_secs(5);

/// The wait before a stream is connected again — broken off as the input is
/// told to stop: a quit waits for the receive threads to have ended (see
/// [`ended_within`]), and one asleep here for ten seconds would outlast it,
/// to wake and connect as the process goes.
fn wait_to_retry(stop: &AtomicBool, ms: u64) {
    let until = Instant::now() + Duration::from_millis(ms);
    while !stop.load(Ordering::SeqCst) {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(Duration::from_millis(20)));
    }
}

/// A decoder for a stream: on the media engine while `use_hardware`, which
/// is cleared for good when the engine will not take the stream.
fn open_decoder(
    params: &ffmpeg_next::codec::Parameters,
    use_hardware: &mut bool,
) -> anyhow::Result<ffmpeg_next::decoder::Video> {
    let _guard = FFMPEG_INIT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match crate::video::hwdecode::open_with(params.clone(), *use_hardware, true) {
        Err(e) if *use_hardware => {
            log::warn!("Stream: hardware decoder would not open ({e}); software");
            *use_hardware = false;
            crate::video::hwdecode::open_with(params.clone(), false, true)
        }
        opened => opened,
    }
}

/// An RGBA frame's rows packed tight, as a texture takes them.
fn packed_rgba(frame: &ffmpeg_next::frame::Video) -> Option<StreamFrame> {
    let (width, height) = (frame.width(), frame.height());
    let row_bytes = width as usize * 4;
    let stride = frame.stride(0);
    let data = frame.data(0);
    let mut out = Vec::with_capacity(row_bytes * height as usize);
    for row in 0..height as usize {
        out.extend_from_slice(data.get(row * stride..row * stride + row_bytes)?);
    }
    Some(StreamFrame {
        data: out,
        width,
        height,
        deep: None,
    })
}

/// A decoded frame of more than eight bits as its planes (see [`Deep`]):
/// ten bits off the media engine (P010), or a software decoder's planes of
/// ten or twelve. `None` for any other frame — eight bits, RGB, a layout
/// not known here, or one larger than a stream's picture is kept — which
/// goes the RGBA way.
fn deep_frame(source: &ffmpeg_next::frame::Video) -> Option<StreamFrame> {
    use ffmpeg_next::format::Pixel;
    // (Colour planes side by side already, bits a sample, and how far its
    // samples are from the top of their 16.)
    let (paired, depth, shift) = match source.format() {
        Pixel::P010LE | Pixel::P210LE => (true, 10, 0),
        Pixel::P016LE => (true, 16, 0),
        Pixel::YUV420P10LE | Pixel::YUV422P10LE | Pixel::YUV444P10LE => (false, 10, 6),
        Pixel::YUV420P12LE | Pixel::YUV422P12LE | Pixel::YUV444P12LE => (false, 12, 4),
        _ => return None,
    };
    let (width, height) = (source.width(), source.height());
    if width == 0 || height == 0 || width > MAX_SIZE.0 || height > MAX_SIZE.1 {
        return None;
    }
    // Rows that run upwards (a negative line size) are not read here: the
    // frame's planes are then no slices from their first byte on.
    // Safety: a decoded frame's own line sizes, read as they are.
    let sizes: [i32; 8] = unsafe { (*source.as_ptr()).linesize };
    let upright = sizes[..3].iter().all(|l| *l >= 0);
    if !upright {
        return None;
    }
    let encoding = crate::video::yuv::YuvEncoding::of(source)?;
    let (kr, kb) = encoding.weights();
    let chroma = (source.plane_width(1), source.plane_height(1));
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = (chroma.0 as usize, chroma.1 as usize);
    if cw == 0 || ch == 0 {
        return None;
    }
    let mut data = vec![0_u8; w * h * 2 + cw * ch * 4];
    let (luma, colour) = data.split_at_mut(w * h * 2);
    // One plane's rows into `out`, each sample moved to the top of its 16.
    let rows = |out: &mut [u8], plane: usize, row_bytes: usize, step: usize, at: usize| -> Option<()> {
        let (stride, bytes) = (source.stride(plane), source.data(plane));
        let rows = out.len() / (row_bytes / 2 * step);
        for row in 0..rows {
            let line = bytes.get(row * stride..row * stride + row_bytes)?;
            let into = &mut out[row * (row_bytes / 2 * step)..(row + 1) * (row_bytes / 2 * step)];
            if shift == 0 && step == 2 {
                into.copy_from_slice(line);
            } else {
                for (o, s) in into[at..].chunks_mut(step).zip(line.as_chunks::<2>().0) {
                    let sample = u16::from_le_bytes(*s) << shift;
                    o[..2].copy_from_slice(&sample.to_le_bytes());
                }
            }
        }
        Some(())
    };
    rows(luma, 0, w * 2, 2, 0)?;
    if paired {
        rows(colour, 1, cw * 4, 2, 0)?;
    } else {
        // Cb and Cr, each to its place of the pair.
        rows(colour, 1, cw * 2, 4, 0)?;
        rows(colour, 2, cw * 2, 4, 2)?;
    }
    Some(StreamFrame {
        data,
        width,
        height,
        deep: Some(Deep {
            chroma,
            encoding: crate::renderer::yuv_planes::PlanesEncoding {
                kr,
                kb,
                full_range: encoding.full_range(),
                depth,
            },
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A local HLS stream (H.264) decodes on the media engine and delivers
    /// frames, as a remote one would.
    #[test]
    fn a_stream_decodes_on_the_media_engine() {
        let dir = tempfile::tempdir().unwrap();
        let playlist = dir.path().join("live.m3u8");
        let made = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
            .args(["-i", "testsrc2=size=640x360:rate=25", "-t", "4"])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "25"])
            .args(["-f", "hls", "-hls_time", "1", "-hls_list_size", "0"])
            .arg(&playlist)
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            return;
        }
        let receiver = Receiving::start(&playlist.to_string_lossy());
        let until = Instant::now() + Duration::from_secs(10);
        while receiver.frames.load(Ordering::Relaxed) == 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        // Frames come at the stream's rate, 25 a second, not all at once as
        // the playlist's segments are read.
        let first = receiver.frames.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_secs(1));
        let in_a_second = receiver.frames.load(Ordering::Relaxed) - first;
        let on_engine = receiver.hardware.load(Ordering::Relaxed);
        let got = receiver.stop().expect("a frame came through");
        assert!(first > 0, "frames came");
        assert!(
            (15..=32).contains(&in_a_second),
            "{in_a_second} frames in a second, at 25 fps"
        );
        assert_eq!((got.width, got.height), (640, 360), "at its own size");
        assert_eq!(got.data.len(), 640 * 360 * 4);
        assert!(
            got.data.chunks(4).any(|px| px[0] > 200),
            "a picture, not black"
        );
        if cfg!(target_os = "macos") {
            assert!(on_engine, "on the media engine");
        }
    }

    /// KJ, 8 Dec 2026, of his camera's ten-bit HEVC over SRT: "but it gets
    /// 10 bits 422 now?" — it got eight: every stream was made RGBA at
    /// eight bits on the CPU. A ten-bit stream's frame now comes as its
    /// planes, ten bits kept, and the picture the GPU makes of them is the
    /// one the eight-bit way gave — the same colours, bar for bar.
    #[test]
    fn a_ten_bit_stream_keeps_its_bits_and_its_colours() {
        let Ok(context) = crate::renderer::context::GpuContext::new_headless() else {
            return;
        };
        if !crate::renderer::yuv_planes::YuvPlanes::supported(&context.device) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let bars = |name: &str, codec: &[&str]| -> Option<std::path::PathBuf> {
            let playlist = dir.path().join(name);
            std::process::Command::new("ffmpeg")
                .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
                .args(["-i", "smptebars=size=640x360:rate=25", "-t", "3"])
                .args(codec)
                .args(["-g", "25", "-colorspace", "bt709", "-color_range", "tv"])
                .args(["-f", "hls", "-hls_time", "1", "-hls_list_size", "0"])
                .arg(&playlist)
                .status()
                .is_ok_and(|s| s.success())
                .then_some(playlist)
        };
        let (Some(eight), Some(ten)) = (
            bars("eight.m3u8", &["-c:v", "libx264", "-pix_fmt", "yuv420p", "-crf", "10"]),
            bars(
                "ten.m3u8",
                &["-c:v", "libx265", "-pix_fmt", "yuv420p10le", "-crf", "10", "-tag:v", "hvc1"],
            ),
        ) else {
            return;
        };
        let frame_of = |playlist: &std::path::Path| {
            let receiver = Receiving::start(&playlist.to_string_lossy());
            let until = Instant::now() + Duration::from_secs(10);
            while receiver.frames.load(Ordering::Relaxed) < 3 && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            receiver.stop().expect("a frame came through")
        };
        let eight = frame_of(&eight);
        assert!(eight.deep.is_none(), "eight bits: RGBA, as before");
        DEEP.store(true, Ordering::Relaxed);
        let ten = frame_of(&ten);
        let deep = ten.deep.expect("ten bits: its planes");
        assert_eq!((ten.width, ten.height), (640, 360));
        assert_eq!(deep.chroma, (320, 180), "colour at half size each way");
        assert_eq!(deep.encoding.depth, 10);
        assert!(!deep.encoding.full_range);
        assert_eq!(ten.data.len(), 640 * 360 * 2 + 320 * 180 * 4);

        let planes = crate::renderer::yuv_planes::YuvPlanes::new(&context.device);
        let mut picture = planes.picture(&context.device, "test", (640, 360), deep.chroma);
        let (luma, colour) = ten.data.split_at(640 * 360 * 2);
        let made = planes
            .convert(&context.device, &context.queue, &mut picture, luma, colour, deep.encoding)
            .expect("the planes fit");
        context.submit([made]);
        assert_eq!(context.errors.fault_count(), 0, "no GPU error");
        let light = crate::renderer::yuv_planes::tests::read(&context, &picture);

        let to_light = |c: u8| {
            let c = f32::from(c) / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        // The middle of each of the seven bars, and of the row below them.
        let mut compared = 0;
        for y in [100_usize, 250, 320] {
            for bar in 0..7_usize {
                let x = bar * 640 / 7 + 45;
                let was = &eight.data[(y * 640 + x) * 4..][..3];
                let now = light[y * 640 + x];
                for channel in 0..3 {
                    let was = to_light(was[channel]);
                    assert!(
                        (now[channel] - was).abs() < 0.02,
                        "bar {bar} row {y} channel {channel}: {} where eight bits gave {was}",
                        now[channel]
                    );
                }
                compared += 1;
            }
        }
        assert_eq!(compared, 21);
        // A picture, not black or grey: the bars' yellow has no blue.
        let yellow = light[100 * 640 + 640 / 7 + 45];
        assert!(yellow[0] > 0.4 && yellow[2] < 0.05, "{yellow:?}");
    }

    /// A stream waiting for its sender — a listener nobody has called yet —
    /// does not hold up another: a second presenter can connect.
    #[test]
    fn a_stream_waiting_for_its_sender_holds_up_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let playlist = dir.path().join("live.m3u8");
        let made = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
            .args(["-i", "testsrc2=size=320x180:rate=25", "-t", "3"])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "25"])
            .args(["-f", "hls", "-hls_time", "1", "-hls_list_size", "0"])
            .arg(&playlist)
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            return;
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let waiting = Receiving::start(&format!("tcp://127.0.0.1:{port}?listen=1"));
        std::thread::sleep(Duration::from_millis(300));
        let other = Receiving::start(&playlist.to_string_lossy());
        let until = Instant::now() + Duration::from_secs(8);
        while other.frames.load(Ordering::Relaxed) == 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let got = other.frames.load(Ordering::Relaxed);
        // The waiting one first: were it holding the other up, the other
        // could not stop.
        assert!(waiting.stop().is_none(), "nobody called the listener");
        other.stop();
        assert!(got > 0, "the other stream played while the first waited");
    }

    /// A sender that goes quiet without hanging up — a dead network, a
    /// crashed encoder behind a live socket — is given up on after the
    /// stall timeout and called again, rather than freezing the input for
    /// good.
    #[test]
    fn a_connection_gone_quiet_is_made_again() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let ts = dir.path().join("sent.ts");
        let made = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
            .args(["-i", "testsrc2=size=320x180:rate=25", "-t", "2"])
            .args([
                "-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "25", "-f", "mpegts",
            ])
            .arg(&ts)
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            return;
        }
        let bytes = std::fs::read(&ts).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (calls_tx, calls) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for mut socket in listener.incoming().flatten() {
                // A second of pictures, then silence, the line kept open.
                let _ = socket.write_all(&bytes[..bytes.len() / 2]);
                held.push(socket);
                if calls_tx.send(()).is_err() {
                    return;
                }
            }
        });
        let receiver = Receiving::start(&format!("tcp://127.0.0.1:{port}"));
        calls
            .recv_timeout(Duration::from_secs(5))
            .expect("it called");
        let again = calls.recv_timeout(Duration::from_secs(12));
        let frames = receiver.frames.load(Ordering::Relaxed);
        receiver.stop();
        assert!(frames > 0, "pictures came before the silence");
        assert!(again.is_ok(), "called again after going quiet");
    }

    /// A stream's sound comes through, for the mixer to play: a stream
    /// input is a remote presenter's voice as well as their picture.
    #[test]
    fn a_streams_sound_comes_through() {
        let dir = tempfile::tempdir().unwrap();
        let playlist = dir.path().join("live.m3u8");
        let made = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
            .args(["-i", "testsrc2=size=320x180:rate=25", "-f", "lavfi"])
            .args(["-i", "sine=frequency=440:sample_rate=44100", "-t", "3"])
            .args([
                "-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "25", "-c:a", "aac",
            ])
            .args(["-f", "hls", "-hls_time", "1", "-hls_list_size", "0"])
            .arg(&playlist)
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            return;
        }
        let receiver = Receiving::start(&playlist.to_string_lossy());
        let until = Instant::now() + Duration::from_secs(8);
        let mut format = None;
        while format.is_none() && Instant::now() < until {
            format = receiver.audio.format();
            std::thread::sleep(Duration::from_millis(10));
        }
        let (tx, rx) = crossbeam_channel::bounded(64);
        if let Ok(mut sink) = receiver.audio.sink.lock() {
            *sink = Some(tx);
        }
        let chunk = rx.recv_timeout(Duration::from_secs(5));
        receiver.stop();
        let (rate, channels, _) = format.expect("sound came");
        assert_eq!((rate, channels), (44_100, 2), "at its own rate, in stereo");
        let chunk = chunk.expect("sound to the mixer");
        let loudest = chunk.samples.iter().fold(0.0_f32, |m, v| m.max(v.abs()));
        assert!(loudest > 0.05, "a tone, not silence: {loudest}");
    }

    /// SRT, both ways round: a stream sent to Nida listening, and one Nida
    /// calls. Needs an FFmpeg built with SRT (Homebrew's `ffmpeg-full`), to
    /// send and to receive.
    #[test]
    fn an_srt_stream_comes_through_either_way() {
        let sender = std::path::Path::new("/opt/homebrew/opt/ffmpeg-full/bin/ffmpeg");
        if !sender.exists() {
            eprintln!("skipping: no ffmpeg-full to send SRT");
            return;
        }
        for (ours, theirs) in [("caller", "listener"), ("listener", "caller")] {
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let receiver = Receiving::start(&format!("srt://127.0.0.1:{port}?mode={ours}"));
            if ours == "listener" {
                std::thread::sleep(Duration::from_millis(500));
            }
            let mut send = std::process::Command::new(sender)
                .args(["-hide_banner", "-loglevel", "error", "-re", "-f", "lavfi"])
                .args(["-i", "testsrc2=size=320x180:rate=25", "-t", "8"])
                .args(["-c:v", "libx264", "-g", "25", "-f", "mpegts"])
                .arg(format!("srt://127.0.0.1:{port}?mode={theirs}"))
                .spawn()
                .expect("ffmpeg-full");
            let until = Instant::now() + Duration::from_secs(8);
            while receiver.frames.load(Ordering::Relaxed) < 10 && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            let frames = receiver.frames.load(Ordering::Relaxed);
            let _ = send.kill();
            let _ = send.wait();
            let last = receiver.stop();
            assert!(frames >= 10, "Nida as {ours}: {frames} frames");
            let last = last.expect("a picture");
            assert_eq!((last.width, last.height), (320, 180));
        }
    }

    /// A camera called again comes into the middle of a GOP. The pictures
    /// before its next key frame cannot be made: given to the media engine
    /// all the same, it refused them and was given up for software for as
    /// long as the input lived. Waited for its key frame, the stream stays
    /// on the media engine, and its pictures come.
    #[test]
    fn a_stream_joined_mid_gop_stays_on_the_media_engine() {
        let sender = std::path::Path::new("/opt/homebrew/opt/ffmpeg-full/bin/ffmpeg");
        let relay = std::path::Path::new("/opt/homebrew/bin/srt-live-transmit");
        if !sender.exists() || !relay.exists() {
            return;
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let udp = std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        // Sent whether anyone listens or not, passed on to whoever calls.
        let mut send = std::process::Command::new(sender)
            .args(["-hide_banner", "-loglevel", "error", "-re", "-f", "lavfi"])
            .args(["-i", "testsrc2=size=1280x720:rate=30", "-t", "20"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "60"])
            .args(["-b:v", "4M", "-maxrate", "4M", "-bufsize", "4M", "-pix_fmt", "yuv420p"])
            .args(["-f", "mpegts"])
            .arg(format!("udp://127.0.0.1:{udp}?pkt_size=1316"))
            .spawn()
            .expect("ffmpeg-full");
        let mut relay = std::process::Command::new(relay)
            .arg(format!("udp://127.0.0.1:{udp}"))
            .arg(format!("srt://127.0.0.1:{port}?mode=listener"))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("srt-live-transmit");
        // Called 2.7 s into it: 0.7 s into a two-second GOP.
        std::thread::sleep(Duration::from_millis(2700));
        let receiver = Receiving::start(&format!("srt://127.0.0.1:{port}?mode=caller"));
        let until = Instant::now() + Duration::from_secs(12);
        while receiver.frames.load(Ordering::Relaxed) < 15 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let frames = receiver.frames.load(Ordering::Relaxed);
        let on_engine = receiver.hardware.load(Ordering::Relaxed);
        let _ = send.kill();
        let _ = send.wait();
        let _ = relay.kill();
        let _ = relay.wait();
        let last = receiver.stop();
        assert!(frames >= 15, "{frames} pictures");
        assert_eq!(last.map(|f| (f.width, f.height)), Some((1280, 720)));
        if cfg!(target_os = "macos") {
            assert!(on_engine, "still on the media engine");
        }
    }

    /// A measurement, run by hand (`-- --ignored probe --nocapture`): how
    /// long a live stream takes to its first picture, and whether its
    /// sound comes, looked into as ffmpeg comes and for a second only. The
    /// sender: H.264 1080p30 at 8 Mbit/s with a FOUR-second GOP and AAC,
    /// joined mid-GOP — the case a short look could fail on.
    #[test]
    #[ignore = "a measurement"]
    fn probe_at_the_connect_of_a_live_stream() {
        let sender = std::path::Path::new("/opt/homebrew/opt/ffmpeg-full/bin/ffmpeg");
        if !sender.exists() {
            return;
        }
        for probe in [0_u32, 1_000_000, 0, 1_000_000] {
            LIVE_PROBE.store(probe, Ordering::Relaxed);
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            // Sent whether anyone listens or not (UDP), and passed on over
            // SRT to whoever calls: a caller comes into the middle of it.
            let udp = std::net::UdpSocket::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let mut send = std::process::Command::new(sender)
                .args(["-hide_banner", "-loglevel", "error", "-re", "-f", "lavfi"])
                .args(["-i", "testsrc2=size=1920x1080:rate=30", "-re", "-f", "lavfi"])
                .args(["-i", "sine=frequency=440:sample_rate=48000", "-t", "40"])
                .args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "120"])
                .args(["-b:v", "8M", "-maxrate", "8M", "-bufsize", "8M", "-pix_fmt", "yuv420p"])
                .args(["-c:a", "aac", "-f", "mpegts"])
                .arg(format!("udp://127.0.0.1:{udp}?pkt_size=1316"))
                .spawn()
                .expect("ffmpeg-full");
            let mut relay = std::process::Command::new("/opt/homebrew/bin/srt-live-transmit")
                .arg(format!("udp://127.0.0.1:{udp}"))
                .arg(format!("srt://127.0.0.1:{port}?mode=listener"))
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("srt-live-transmit");
            // Called five and a half seconds into it: a second and a half
            // into a GOP.
            std::thread::sleep(Duration::from_millis(5500));
            let began = Instant::now();
            let receiver = Receiving::start(&format!("srt://127.0.0.1:{port}?mode=caller"));
            let until = Instant::now() + Duration::from_secs(20);
            while receiver.frames.load(Ordering::Relaxed) == 0 && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            let first = began.elapsed();
            std::thread::sleep(Duration::from_secs(3));
            let frames = receiver.frames.load(Ordering::Relaxed);
            let sound = receiver.audio.format.load(Ordering::SeqCst);
            let delay = receiver.delay.load(Ordering::Relaxed);
            let on_engine = receiver.hardware.load(Ordering::Relaxed);
            let _ = send.kill();
            let _ = send.wait();
            let _ = relay.kill();
            let _ = relay.wait();
            let last = receiver.stop();
            eprintln!(
                "probe {probe}: first picture after {:.2} s; {frames} pictures in 3 s more; \
                 sound {} Hz; {delay} ms behind; on the engine {on_engine}; size {:?}",
                first.as_secs_f64(),
                sound >> 16,
                last.map(|f| (f.width, f.height))
            );
        }
        LIVE_PROBE.store(0, Ordering::Relaxed);
    }

    /// Nida's own SRT output (Setup → Outputs → SRT, listening) reaches an
    /// SRT input calling it. Runs only where the `ffmpeg` found first can
    /// send SRT — Homebrew's `ffmpeg-full`, which Nida puts first on its own
    /// path; the plain `ffmpeg` cannot.
    #[test]
    fn nidas_srt_output_reaches_an_srt_input() {
        let protocols = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-protocols"])
            .output();
        let can = protocols.is_ok_and(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .any(|l| l.trim() == "srt")
        });
        if !can {
            eprintln!("skipping: the ffmpeg on PATH has no SRT");
            return;
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let url = format!("srt://127.0.0.1:{port}");
        let mut output = crate::renderer::FfmpegSubprocess::spawn_srt(
            &url,
            &crate::renderer::context::SrtCodec::H264,
            crate::engine::value::render::PresentationRequest::default(),
            320,
            180,
            25,
            None,
        )
        .expect("SRT output");
        let receiver = Receiving::start(&format!("{url}?mode=caller"));
        let frame = vec![200u8; 320 * 180 * 4];
        let until = Instant::now() + Duration::from_secs(10);
        while receiver.frames.load(Ordering::Relaxed) < 10 && Instant::now() < until {
            output.feed_frame(&frame);
            std::thread::sleep(Duration::from_millis(40));
        }
        let frames = receiver.frames.load(Ordering::Relaxed);
        output.stop();
        let last = receiver.stop();
        assert!(frames >= 10, "{frames} frames came through");
        let last = last.expect("a picture");
        assert_eq!((last.width, last.height), (320, 180));
        assert!(last.data[0] > 150, "the grey sent: {}", last.data[0]);
    }

    /// A receive thread on `url`, for a test.
    struct Receiving {
        frame: Arc<FrameSlot>,
        frames: Arc<AtomicU64>,
        audio: Arc<StreamAudio>,
        stop: Arc<AtomicBool>,
        hardware: Arc<AtomicBool>,
        /// What the last picture shown was behind its packet's coming, ms.
        delay: Arc<AtomicU32>,
        thread: std::thread::JoinHandle<()>,
    }

    impl Receiving {
        /// As the app starts one: SRT and RTMP live, HLS and DASH by the
        /// times they carry.
        fn start(url: &str) -> Self {
            Self::start_as(url, url.starts_with("srt://") || url.starts_with("rtmp://"))
        }

        fn start_as(url: &str, live: bool) -> Self {
            Self::start_how(url, live, false)
        }

        /// An RTMP input set to Listen, on `url`.
        fn listening(url: &str) -> Self {
            Self::start_how(url, true, true)
        }

        fn start_how(url: &str, live: bool, listen: bool) -> Self {
            let url = url.to_string();
            let frame: Arc<FrameSlot> = Arc::new(Mutex::new(None));
            let frames = Arc::new(AtomicU64::new(0));
            let audio = Arc::new(StreamAudio::default());
            let stop = Arc::new(AtomicBool::new(false));
            let connected = Arc::new(AtomicBool::new(false));
            let hardware = Arc::new(AtomicBool::new(false));
            let delay = Arc::new(AtomicU32::new(0));
            let thread = {
                let (frame, frames, audio, stop, hardware, delay) = (
                    frame.clone(),
                    frames.clone(),
                    audio.clone(),
                    stop.clone(),
                    hardware.clone(),
                    delay.clone(),
                );
                std::thread::spawn(move || {
                    let _counted = Counted::new();
                    stream_receive_thread(
                        &url, "test", &frame, &frames, &audio, &stop, &connected, &hardware,
                        &delay, &Arc::new(Mutex::new(None)), live, listen,
                    );
                })
            };
            Self {
                frame,
                frames,
                audio,
                stop,
                hardware,
                delay,
                thread,
            }
        }

        /// Stop it, and the last picture it left.
        fn stop(self) -> Option<StreamFrame> {
            self.stop.store(true, Ordering::SeqCst);
            let _ = self.thread.join();
            self.frame.lock().unwrap().take()
        }
    }

    #[test]
    fn frames_are_shown_at_the_times_they_carry() {
        let start = Instant::now();
        let mut pacer = Pacer::default();
        let hold = Duration::from_secs_f64(Pacer::HOLD);
        // The first is held a moment, to ride out the network.
        assert_eq!(pacer.wait(Some(10.0), start), hold);
        // One 40 ms on waits till then — a burst arrives all at once.
        let at = |ms: u64| start + Duration::from_millis(ms);
        assert_eq!(
            pacer.wait(Some(10.04), at(0)),
            hold + Duration::from_millis(40)
        );
        // One that arrives late shows at once.
        assert_eq!(pacer.wait(Some(10.08), at(300)), Duration::ZERO);
        // A frame without a time shows at once.
        assert_eq!(pacer.wait(None, at(300)), Duration::ZERO);
    }

    /// What was in line when a live stream connected is gone through, not
    /// carried: a second of the stream read all at once, then frames as the
    /// camera makes them — each of those is due a moment after it came.
    /// Paced from the first frame read, as HLS is, each waits a second more
    /// (KJ's Z CAM over SRT, 8 Dec 2026: a second behind its own HDMI).
    #[test]
    fn a_live_streams_line_at_the_connect_is_gone_through() {
        let start = Instant::now();
        let ms = |ms: u64| start + Duration::from_millis(ms);
        let hold = Duration::from_secs_f64(LivePacer::HOLD);
        let near = |a: Duration, b: Duration| a.abs_diff(b) < Duration::from_millis(3);
        let mut live = LivePacer::default();
        let mut by_first = Pacer::default();
        // Twenty-five frames in line, a second of the stream, come at once.
        for i in 0..25_u64 {
            let at = 100.0 + i as f64 * 0.04;
            let due = live.due(Some(at), ms(i * 2));
            by_first.wait(Some(at), ms(i * 2));
            if i == 24 {
                assert!(near(due - ms(48), hold), "the newest of them, a moment on");
            }
        }
        // The first of them is long past its time by now: not waited for.
        assert!(live.due(Some(100.0), ms(48)) < ms(48));
        // From then on, a frame every 40 ms as it is made.
        for k in 1..=100_u64 {
            let (at, came) = (100.96 + k as f64 * 0.04, ms(48 + k * 40));
            let due = live.due(Some(at), came);
            assert!(near(due - came, hold), "frame {k}: {:?} after it came", due - came);
            let waits = by_first.wait(Some(at), came);
            assert!(waits > Duration::from_millis(900), "paced from the first: {waits:?}");
        }
    }

    /// A live stream's frame that comes late is shown as it comes and leaves
    /// the others at their times; a sender that stood for two seconds and
    /// then sends what it held is caught up with; and a frame with no time
    /// shows as it comes.
    #[test]
    fn a_live_stream_keeps_to_the_least_delay_it_has_seen() {
        let start = Instant::now();
        let ms = |ms: u64| start + Duration::from_millis(ms);
        let hold = Duration::from_secs_f64(LivePacer::HOLD);
        let near = |a: Duration, b: Duration| a.abs_diff(b) < Duration::from_millis(3);
        let mut live = LivePacer::default();
        for k in 0..50_u64 {
            live.due(Some(k as f64 * 0.04), ms(k * 40));
        }
        // One held up 30 ms on its way: due when the others' pace says,
        // which is 20 ms after it came — and the next is as before.
        let due = live.due(Some(2.0), ms(2030));
        assert!(near(due - ms(2000), hold), "{:?}", due - ms(2000));
        let due = live.due(Some(2.04), ms(2040));
        assert!(near(due - ms(2040), hold));
        // The sender stands two seconds, then sends the fifty frames it
        // held in a tenth of a second, and goes on as before.
        let mut due = ms(0);
        for k in 0..50_u64 {
            due = live.due(Some(2.08 + k as f64 * 0.04), ms(4080 + k * 2));
        }
        assert!(near(due - ms(4178), hold), "caught up with: {:?}", due - ms(4178));
        let due = live.due(Some(4.08), ms(4218));
        assert!(near(due - ms(4218), hold));
        assert_eq!(live.due(None, ms(5000)), ms(5000));
    }

    /// Over a real SRT link from this Mac to itself, a stream sent as it is
    /// made is shown within a tenth of a second and a half of its packets'
    /// coming, once it has run a few seconds — the decoding, and the moment
    /// held in hand. Needs an FFmpeg built with SRT to send.
    #[test]
    fn a_live_srt_stream_is_shown_as_it_comes() {
        let sender = std::path::Path::new("/opt/homebrew/opt/ffmpeg-full/bin/ffmpeg");
        if !sender.exists() {
            eprintln!("skipping: no ffmpeg-full to send SRT");
            return;
        }
        let behind = |live: bool| {
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let receiver = Receiving::start_as(&format!("srt://127.0.0.1:{port}?mode=listener"), live);
            std::thread::sleep(Duration::from_millis(500));
            let mut send = std::process::Command::new(sender)
                .args(["-hide_banner", "-loglevel", "error", "-re", "-f", "lavfi"])
                .args(["-i", "testsrc2=size=640x360:rate=25", "-t", "12"])
                .args(["-c:v", "libx264", "-tune", "zerolatency", "-g", "25", "-f", "mpegts"])
                .arg(format!("srt://127.0.0.1:{port}?mode=caller"))
                .spawn()
                .expect("ffmpeg-full");
            // Three seconds of it shown, then the most it is behind over
            // the second after.
            let until = Instant::now() + Duration::from_secs(12);
            while receiver.frames.load(Ordering::Relaxed) < 75 && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            let shown = receiver.frames.load(Ordering::Relaxed);
            let mut most = 0;
            for _ in 0..50 {
                most = most.max(receiver.delay.load(Ordering::Relaxed));
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = send.kill();
            let _ = send.wait();
            receiver.stop();
            (shown, most)
        };
        let (shown, most) = behind(true);
        eprintln!("live: {shown} frames shown, {most} ms behind at the most");
        assert!(shown >= 75, "{shown} frames shown");
        assert!(most > 0 && most < 150, "{most} ms behind its packets' coming");
    }

    /// A jump in the stream's clock — a sender restarted, a new HLS
    /// segment numbering — starts the clock again rather than waiting on it.
    #[test]
    fn a_jump_in_the_streams_clock_starts_the_clock_again() {
        let start = Instant::now();
        let hold = Duration::from_secs_f64(Pacer::HOLD);
        let mut pacer = Pacer::default();
        pacer.wait(Some(5.0), start);
        assert_eq!(pacer.wait(Some(500.0), start), hold, "far ahead");
        assert_eq!(pacer.wait(Some(2.0), start), hold, "back in time");
        let later = start + Duration::from_secs(2);
        assert_eq!(pacer.wait(Some(2.04), later), hold, "long behind: a stall");
    }

    /// A quit waits for the stream inputs to have closed: one listening for
    /// a sender that never comes — inside the SRT library all the while —
    /// is told to stop, and has ended, its connection closed, well within
    /// the wait. (The process going with it still in there brought Nida
    /// down on its way out.)
    #[test]
    fn a_stream_listening_has_ended_soon_after_it_is_told_to_stop() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let receiver = Receiving::start(&format!("srt://127.0.0.1:{port}?mode=listener"));
        std::thread::sleep(Duration::from_millis(600));
        assert!(RECEIVING.load(Ordering::SeqCst) >= 1, "listening");
        receiver.stop.store(true, Ordering::SeqCst);
        let told = Instant::now();
        // (Other tests' receivers run beside this one: its own thread is
        // what is waited for.)
        while !receiver.thread.is_finished() && told.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(receiver.thread.is_finished(), "ended");
        assert!(told.elapsed() < Duration::from_secs(2), "soon: {:?}", told.elapsed());
        // (No count compared: other tests' receivers start and end beside
        // this one.)
        let _ = ended_within(Duration::ZERO);
    }

    /// The wait before a stream is tried again ends as the input is told
    /// to stop (a quit waits for the thread: ten seconds asleep would
    /// outlast it), and lasts its time otherwise.
    #[test]
    fn the_wait_to_retry_ends_as_the_stream_is_told_to_stop() {
        let stop = Arc::new(AtomicBool::new(false));
        let began = Instant::now();
        wait_to_retry(&stop, 60);
        assert!(began.elapsed() >= Duration::from_millis(60));
        let teller = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                stop.store(true, Ordering::SeqCst);
            })
        };
        let began = Instant::now();
        wait_to_retry(&stop, 10_000);
        assert!(began.elapsed() < Duration::from_secs(2), "{:?}", began.elapsed());
        teller.join().unwrap();
    }

    /// A receiver as the manager holds one, with no thread: its state set
    /// by hand.
    fn receiver(url: &str) -> StreamReceiver {
        StreamReceiver {
            url: url.into(),
            protocol: StreamProtocol::Srt {
                mode: SrtMode::Listener,
            },
            frame_data: Arc::default(),
            frames: Arc::default(),
            audio: Arc::default(),
            stop_flag: Arc::default(),
            connected: Arc::default(),
            hardware: Arc::default(),
            delay_ms: Arc::default(),
            problem: Arc::default(),
            said: Said::default(),
            thread: None,
            width: 0,
            height: 0,
            bits: None,
            last_picture: None,
        }
    }

    /// KJ, 8 Dec 2026: "why lan input hangs when i change settings?" — the
    /// camera had stopped sending, and its last picture stayed up with no
    /// word. A stream that was showing and stops is told of, once; and once
    /// more when it is back. One that never showed — a listener waiting for
    /// its sender — is told nothing of.
    #[test]
    fn a_stream_that_stops_sending_is_told_of_and_when_it_is_back() {
        let mut manager = StreamManager::new();
        manager.receivers.push(receiver("srt://0.0.0.0:9010"));
        let url = || "srt://0.0.0.0:9010".to_string();
        assert!(manager.take_news().is_empty(), "waiting for its sender");
        manager.receivers[0].connected.store(true, Ordering::SeqCst);
        manager.receivers[0].last_picture = Some(Instant::now());
        assert!(manager.take_news().is_empty(), "showing");
        assert_eq!(manager.quiet(0), None);
        manager.receivers[0].connected.store(false, Ordering::SeqCst);
        assert_eq!(manager.take_news(), [StreamNews::Stopped { url: url() }]);
        assert!(manager.take_news().is_empty(), "told once");
        assert!(manager.quiet(0).is_some(), "its last picture still up, since when");
        manager.receivers[0].connected.store(true, Ordering::SeqCst);
        assert_eq!(manager.take_news(), [StreamNews::Back { url: url() }]);
        assert!(manager.take_news().is_empty());
    }

    /// A stream that put a picture up and was gone again between two
    /// looks — never seen connected here — is told of all the same: its
    /// picture is up, and it is not sending.
    #[test]
    fn a_stream_gone_between_two_looks_is_told_of_all_the_same() {
        let mut manager = StreamManager::new();
        manager.receivers.push(receiver("srt://0.0.0.0:9011"));
        manager.receivers[0].last_picture = Some(Instant::now());
        assert_eq!(
            manager.take_news(),
            [StreamNews::Stopped {
                url: "srt://0.0.0.0:9011".into()
            }]
        );
        assert!(manager.take_news().is_empty(), "told once");
    }

    /// KJ's SRT input on port 9000, which OSC had: "Address already in use"
    /// every ten seconds in the log, and on the input nothing. Why a stream
    /// cannot connect is told once for each reason, and is to be had for as
    /// long as it holds.
    #[test]
    fn why_a_stream_cannot_connect_is_told_once() {
        let mut manager = StreamManager::new();
        manager.receivers.push(receiver("srt://0.0.0.0:9000"));
        let cannot = |why: &str| StreamNews::CannotConnect {
            url: "srt://0.0.0.0:9000".into(),
            why: why.into(),
        };
        *manager.receivers[0].problem.lock().unwrap() = Some("Address already in use".into());
        assert_eq!(manager.take_news(), [cannot("Address already in use")]);
        assert!(manager.take_news().is_empty(), "the same again is not told again");
        assert_eq!(manager.problem(0).as_deref(), Some("Address already in use"));
        *manager.receivers[0].problem.lock().unwrap() = Some("No route to host".into());
        assert_eq!(manager.take_news(), [cannot("No route to host")]);
        // Stopped by the operator, it has no more to say.
        *manager.receivers[0].problem.lock().unwrap() = Some("Immediate exit requested".into());
        manager.receivers[0].stop_flag.store(true, Ordering::SeqCst);
        assert!(manager.take_news().is_empty());
    }

    #[test]
    fn stream_manager_new_empty() {
        let mgr = StreamManager::new();
        assert_eq!(mgr.receivers.len(), 0);
        assert_eq!(mgr.textures.len(), 0);
        assert!(!mgr.is_connected(0));
        assert!(mgr.texture_view(0).is_none());
        assert!(mgr.receiver_dimensions(0).is_none());
    }

    #[test]
    fn stream_manager_receiver_count_empty() {
        let mgr = StreamManager::new();
        assert_eq!(mgr.receiver_count(), 0);
    }

    #[test]
    fn stream_manager_receiver_url_out_of_bounds() {
        let mgr = StreamManager::new();
        assert!(mgr.receiver_url(0).is_none());
        assert!(mgr.receiver_url(999).is_none());
    }

    #[test]
    fn stream_manager_receiver_mode_out_of_bounds() {
        let mgr = StreamManager::new();
        assert!(mgr.receiver_mode(0).is_none());
        assert!(mgr.receiver_mode(999).is_none());
    }

    #[test]
    fn stream_manager_is_connected_out_of_bounds() {
        let mgr = StreamManager::new();
        assert!(!mgr.is_connected(0));
        assert!(!mgr.is_connected(100));
    }

    #[test]
    fn stream_manager_receiver_dimensions_out_of_bounds() {
        let mgr = StreamManager::new();
        assert!(mgr.receiver_dimensions(0).is_none());
    }

    #[test]
    fn stream_manager_stop_receive_out_of_bounds_no_panic() {
        let mut mgr = StreamManager::new();
        mgr.stop_receive(0);
        mgr.stop_receive(999);
    }

    /// Max5, 9 Dec 2026: KJ's SRT layer deleted, and its receiver was
    /// listed on. It also kept all it held — its picture, its planes, the
    /// frame in hand — for as long as Nida ran: an input taken off and
    /// added again five times took 192 MB to 472 on the mini. A receiver
    /// taken off lets go of everything, its thread ends, and the address
    /// added again is a receiver of its own.
    #[test]
    fn a_receiver_taken_off_lets_go_of_what_it_held() {
        let Ok(context) = crate::renderer::context::GpuContext::new_headless() else {
            return;
        };
        let mut streams = StreamManager::new();
        // (Nobody answers there: it goes on trying, as a camera not yet on.)
        let address = "srt://127.0.0.1:9";
        let protocol = StreamProtocol::Srt {
            mode: SrtMode::Caller,
        };
        let first = streams
            .start_receive(address, protocol.clone(), &context.device)
            .expect("a receiver");
        assert!(streams.texture_view(first).is_some());
        assert!(!streams.taken_off(first));
        // A ten-bit picture shown — its planes made — where the GPU takes
        // them; an eight-bit one else.
        let deep = crate::renderer::yuv_planes::YuvPlanes::supported(&context.device).then_some(Deep {
            chroma: (2, 2),
            encoding: crate::renderer::yuv_planes::PlanesEncoding {
                kr: 0.2126,
                kb: 0.0722,
                full_range: false,
                depth: 10,
            },
        });
        let frame = || StreamFrame {
            data: vec![0; if deep.is_some() { 4 * 4 * 2 + 2 * 2 * 4 } else { 4 * 4 * 4 }],
            width: 4,
            height: 4,
            deep,
        };
        *streams.receivers[first].frame_data.lock().unwrap() = Some(frame());
        context.submit(streams.update(&context.device, &context.queue));
        assert_eq!(streams.bits(first), Some(if deep.is_some() { 10 } else { 8 }));
        assert_eq!(streams.deep[first].is_some(), deep.is_some(), "its planes, of ten bits");
        assert_eq!(streams.receiver_dimensions(first), Some((4, 4)));
        // And the next frame in hand.
        *streams.receivers[first].frame_data.lock().unwrap() = Some(frame());
        let in_hand = Arc::downgrade(&streams.receivers[first].frame_data);
        let its_sound = Arc::downgrade(&streams.receivers[first].audio);

        streams.stop_receive(first);

        assert!(streams.taken_off(first));
        assert!(streams.texture_view(first).is_none(), "its picture let go of");
        assert!(streams.deep[first].is_none());
        assert_eq!(streams.bits(first), None);
        assert_eq!(streams.quiet(first), None, "not a stream gone quiet: none at all");
        assert!(!streams.is_connected(first));
        assert!(streams.take_news().is_empty(), "nothing to say of it");
        // Its thread ends — its connection closed — and with it goes the
        // frame it had in hand and its sound's way to the mixer.
        let until = Instant::now() + Duration::from_secs(10);
        while (in_hand.strong_count() > 0 || its_sound.strong_count() > 0) && Instant::now() < until
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(in_hand.strong_count(), 0, "the frame in hand went with its thread");
        assert_eq!(its_sound.strong_count(), 0);
        // Nothing comes of it again, and no sound is asked of it.
        *streams.receivers[first].frame_data.lock().unwrap() = Some(frame());
        assert!(streams.update(&context.device, &context.queue).is_empty());
        let (sink, _mixer) = crossbeam_channel::bounded(1);
        streams.set_audio_sink(first, sink);
        assert!(streams.receivers[first].audio.sink.lock().unwrap().is_none());
        assert!(streams.texture_view(first).is_none(), "no picture made for it again");
        assert_eq!(streams.bits(first), None);
        // Taken off twice: as once.
        streams.stop_receive(first);

        // The address added again: a receiver of its own, with its picture.
        let again = streams
            .start_receive(address, protocol, &context.device)
            .expect("a receiver");
        assert_ne!(again, first);
        assert!(streams.texture_view(again).is_some());
        assert!(!streams.taken_off(again));
        assert!(streams.taken_off(first), "the first stays as it was left");
        streams.stop_receive(again);
    }

    #[test]
    fn stream_protocol_srt_serialization() {
        let proto = StreamProtocol::Srt {
            mode: SrtMode::Listener,
        };
        let json = serde_json::to_string(&proto).unwrap();
        let restored: StreamProtocol = serde_json::from_str(&json).unwrap();
        assert_eq!(
            restored,
            StreamProtocol::Srt {
                mode: SrtMode::Listener
            }
        );
    }

    #[test]
    fn stream_protocol_hls_serialization() {
        let proto = StreamProtocol::Hls;
        let json = serde_json::to_string(&proto).unwrap();
        let restored: StreamProtocol = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, StreamProtocol::Hls);
    }

    #[test]
    fn stream_protocol_dash_serialization() {
        let proto = StreamProtocol::Dash;
        let json = serde_json::to_string(&proto).unwrap();
        let restored: StreamProtocol = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, StreamProtocol::Dash);
    }

    #[test]
    fn srt_mode_serialization_roundtrip() {
        let listener = SrtMode::Listener;
        let json = serde_json::to_string(&listener).unwrap();
        let restored: SrtMode = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, SrtMode::Listener);

        let caller = SrtMode::Caller;
        let json = serde_json::to_string(&caller).unwrap();
        let restored: SrtMode = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, SrtMode::Caller);
    }

    #[test]
    fn srt_mode_display() {
        assert_eq!(format!("{}", SrtMode::Listener), "Listener");
        assert_eq!(format!("{}", SrtMode::Caller), "Caller");
    }

    #[test]
    fn srt_mode_equality() {
        assert_eq!(SrtMode::Listener, SrtMode::Listener);
        assert_eq!(SrtMode::Caller, SrtMode::Caller);
        assert_ne!(SrtMode::Listener, SrtMode::Caller);
    }

    #[test]
    fn srt_mode_clone() {
        let original = SrtMode::Caller;
        let cloned = original;
        assert_eq!(original, cloned);
    }

    #[test]
    fn srt_mode_debug() {
        let debug = format!("{:?}", SrtMode::Listener);
        assert!(debug.contains("Listener"));
        let debug = format!("{:?}", SrtMode::Caller);
        assert!(debug.contains("Caller"));
    }

    #[test]
    fn srt_mode_deserialize_from_string() {
        // Verify it can deserialize from JSON strings
        let listener: SrtMode = serde_json::from_str("\"Listener\"").unwrap();
        assert_eq!(listener, SrtMode::Listener);
        let caller: SrtMode = serde_json::from_str("\"Caller\"").unwrap();
        assert_eq!(caller, SrtMode::Caller);
    }

    #[test]
    fn srt_mode_deserialize_invalid() {
        let result: Result<SrtMode, _> = serde_json::from_str("\"InvalidMode\"");
        assert!(result.is_err());
    }

    /// A camera read by its address is shown as it comes, and an RTSP one
    /// called over TCP unless its address ends `#udp` — Nida's own mark,
    /// which the camera is not sent.
    #[test]
    fn an_rtsp_address_is_live_and_called_over_tcp_unless_marked() {
        assert!(address_is_live("rtsp://10.98.32.1/live_stream"));
        assert!(address_is_live("RTSP://cam/1"));
        assert!(address_is_live("udp://239.0.0.1:1234"));
        assert!(!address_is_live("https://example.com/live.m3u8"));
        assert!(!address_is_live("/tmp/live.m3u8"));
        let (address, options) = how_to_open("rtsp://10.98.32.1/live_stream", false);
        assert_eq!(address, "rtsp://10.98.32.1/live_stream");
        assert_eq!(options.get("rtsp_transport"), Some("tcp"));
        // (Looked into as ffmpeg comes: see `LIVE_PROBE`.)
        assert_eq!(options.get("probesize"), None);
        assert_eq!(options.get("timeout"), Some("5000000"), "five seconds to answer");
        let (address, options) = how_to_open("rtsp://10.98.32.1/live_stream#udp", false);
        assert_eq!(address, "rtsp://10.98.32.1/live_stream");
        assert_eq!(options.get("rtsp_transport"), Some("udp"));
        // The scheme in small letters, as ffmpeg knows it; a `#` that is
        // not the mark is the address's own; TLS is TCP whatever is asked.
        let (address, options) = how_to_open("RTSP://cam/a#b#UDP", false);
        assert_eq!(address, "rtsp://cam/a#b");
        assert_eq!(options.get("rtsp_transport"), Some("udp"));
        let (address, options) = how_to_open("rtsps://cam/a#udp", false);
        assert_eq!(address, "rtsps://cam/a");
        assert_eq!(options.get("rtsp_transport"), Some("tcp"));
        assert_eq!(rtsp_unmarked("rtsp://cam/a#tcp"), ("rtsp://cam/a", false));
        assert_eq!(rtsp_unmarked("rtsp://cam/a#x"), ("rtsp://cam/a#x", false));
        // Letters of more than a byte at its end (typed into the tab, this
        // brought the window down: cut inside one).
        assert_eq!(rtsp_unmarked("rtsp://cam/éabc"), ("rtsp://cam/éabc", false));
        assert_eq!(rtsp_unmarked("rtsp://cam/ąžė"), ("rtsp://cam/ąžė", false));
        assert_eq!(rtsp_unmarked("é"), ("é", false));
        assert_eq!(rtsp_unmarked("rtsp://cam/ž#udp"), ("rtsp://cam/ž", true));
        // Any other address goes as it is, with nothing set.
        let (address, options) = how_to_open("https://example.com/a.m3u8#x", false);
        assert_eq!(address, "https://example.com/a.m3u8#x");
        assert_eq!(options.iter().count(), 0);
        // Its scheme in small letters, the rest as typed.
        let (address, options) = how_to_open("SRT://Cam.local:9091?Mode=caller", false);
        assert_eq!(address, "srt://Cam.local:9091?Mode=caller");
        assert_eq!(options.iter().count(), 0);
        assert_eq!(how_to_open("/Users/kj/A.m3u8", false).0, "/Users/kj/A.m3u8");
        // What stands before a `://` further in is no scheme.
        for address in ["/Volumes/Show://Feed.ts", "data:,P3 MARK://x", "Show A://b"] {
            assert_eq!(how_to_open(address, false).0, address);
        }
    }

    /// KJ, 9 Dec 2026: his camera's `rtsp://` address typed into the RTMP
    /// tab (set to Listen as it comes) made an input that never connected.
    /// An address asked for as SRT or RTMP that is plainly something else
    /// is read by its address; nothing else is read otherwise than it was.
    #[test]
    fn an_address_that_is_plainly_another_kind_is_read_by_its_address() {
        let (srt_listen, srt_call) = (
            StreamProtocol::Srt { mode: SrtMode::Listener },
            StreamProtocol::Srt { mode: SrtMode::Caller },
        );
        let (rtmp_listen, rtmp_pull) = (
            StreamProtocol::Rtmp { mode: RtmpMode::Listen },
            StreamProtocol::Rtmp { mode: RtmpMode::Pull },
        );
        let pushed_or_called = [&srt_listen, &srt_call, &rtmp_listen, &rtmp_pull];
        // A camera's stream, or one of segments, asked for as SRT or RTMP.
        for asked in pushed_or_called {
            for address in [
                "rtsp://10.98.32.1/live_stream",
                "RTSP://cam/1#udp",
                "rtsps://cam/1",
                "rtp://239.0.0.1:5004",
                "udp://@:1234",
                "https://x/live/a.m3u8?t=1",
                "http://x/a.mpd",
            ] {
                assert_eq!(protocol_for(address, asked.clone()), StreamProtocol::Hls, "{address} as {asked:?}");
            }
        }
        // The other's address.
        assert_eq!(protocol_for("srt://cam:9091", rtmp_pull.clone()), StreamProtocol::Hls);
        assert_eq!(protocol_for("srt://:9710", rtmp_listen.clone()), StreamProtocol::Hls);
        assert_eq!(protocol_for("rtmp://server/app/key", srt_call.clone()), StreamProtocol::Hls);
        assert_eq!(protocol_for("RTMPS://server/app/key", srt_listen.clone()), StreamProtocol::Hls);
        // Its own kind: as asked, which end calls with it.
        assert_eq!(protocol_for("srt://cam:9091", srt_call.clone()), srt_call);
        assert_eq!(protocol_for("srt://:9710", srt_listen.clone()), srt_listen);
        assert_eq!(protocol_for("rtmp://0.0.0.0:1935/live/stream", rtmp_listen.clone()), rtmp_listen);
        assert_eq!(protocol_for("rtmps://server/app/key", rtmp_pull.clone()), rtmp_pull);
        // No scheme, or one not known here: as asked.
        for asked in pushed_or_called {
            for address in ["10.98.32.1:9091", "/Users/kj/a.m3u8", "tcp://10.0.0.1:9", "file:///a.ts"] {
                assert_eq!(protocol_for(address, asked.clone()), *asked, "{address}");
            }
        }
        // Asked for by its address: read so, whatever its scheme — as every
        // show has had it (an SRT address with its own `mode=` among them).
        for asked in [StreamProtocol::Hls, StreamProtocol::Dash] {
            for address in [
                "srt://192.168.1.5:9710?mode=listener",
                "srt://:9710",
                "rtmp://:1935/live/key",
                "rtmp://0.0.0.0:1935/live/stream",
                "rtsp://cam/1",
                "https://x/a.mpd",
                "/Users/kj/a.m3u8",
            ] {
                assert_eq!(protocol_for(address, asked.clone()), asked, "{address}");
            }
        }
    }

    /// An RTMP input set to Listen was given to ffmpeg as
    /// `rtmp://…?listen=1` — which ffmpeg's RTMP reads as part of the
    /// stream's name, and CALLS the address ("Connection refused", every
    /// ten seconds, KJ's log, 9 Dec 2026). `listen` is given as the option
    /// it is, by the mode asked for — the address as it was typed — and an
    /// encoder that pushes to Nida is shown: also after a call that said
    /// nothing, which is let go of.
    #[test]
    fn an_rtmp_input_that_listens_is_listened_for() {
        let typed = "rtmp://0.0.0.0:1935/live/stream?key=a&listen=1";
        let (address, options) = how_to_open(typed, true);
        assert_eq!(address, typed, "as typed");
        assert_eq!(options.get("listen"), Some("1"));
        assert_eq!(options.get("rw_timeout"), Some("5000000"));
        // One that pulls — whatever its address ends in — and other kinds.
        for url in [typed, "rtmp://server/app/key", "srt://:9710?mode=listener"] {
            let (address, options) = how_to_open(url, false);
            assert_eq!(address, url);
            assert_eq!(options.iter().count(), 0, "{url}");
        }
        // The call every build before made of an input set to Listen.
        assert_eq!(listen_marked("rtmp://203.0.113.7/live/cam"), "rtmp://203.0.113.7/live/cam?listen=1");
        assert_eq!(listen_marked("rtmp://h/live/cam?k=1"), "rtmp://h/live/cam?k=1&listen=1");
        // Called first; listened on when nobody took the call; and as it
        // first brought its stream, from then on.
        let (called, listened) = (RtmpWay::Called, RtmpWay::Listened);
        assert_eq!(RtmpWay::of_try(None, false), called);
        assert_eq!(RtmpWay::of_try(None, true), listened);
        for refused in [false, true] {
            assert_eq!(RtmpWay::of_try(Some(called), refused), called);
            assert_eq!(RtmpWay::of_try(Some(listened), refused), listened);
        }
        // An address that names no host can be listened on; one that
        // names one — a server's, this Mac's own — or `rtmps://` cannot:
        // it is only ever called, as before.
        for any in ["rtmp://0.0.0.0:1935/live/stream", "rtmp://:1935/a", "RTMP://0.0.0.0/live", "rtmp://[::]:1935/a", "rtmp://user@0.0.0.0:1935/a", "rtmp://"] {
            assert!(rtmp_can_listen(any), "{any}");
        }
        for named in [
            "rtmp://203.0.113.7/live/cam",
            "rtmp://127.0.0.1:1935/live/cam",
            "rtmp://localhost/live/cam",
            "rtmp://[::1]/a",
            "rtmp://server.example:1935/a?b=c",
            "rtmps://0.0.0.0:443/live/cam",
            "srt://0.0.0.0:9710",
        ] {
            assert!(!rtmp_can_listen(named), "{named}");
        }

        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let address = format!("rtmp://127.0.0.1:{port}/live/stream");
        let receiver = Receiving::listening(&format!("rtmp://0.0.0.0:{port}/live/stream"));
        // A call that says nothing (a port scan, a browser) takes the
        // listening up: held open here past the five seconds it is given.
        let until = Instant::now() + Duration::from_secs(5);
        let mut silent = None;
        while silent.is_none() && Instant::now() < until {
            silent = std::net::TcpStream::connect(("127.0.0.1", port)).ok();
            std::thread::sleep(Duration::from_millis(20));
        }
        let silent = silent.expect("it listens: the port takes a call");
        let push = || {
            std::process::Command::new("ffmpeg")
                .args(["-hide_banner", "-loglevel", "error", "-re", "-f", "lavfi"])
                .args(["-i", "testsrc2=size=320x180:rate=25", "-t", "8"])
                .args(["-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency"])
                .args(["-g", "25", "-pix_fmt", "yuv420p", "-f", "flv"])
                .arg(&address)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
        };
        let Ok(mut pushed) = push() else {
            let _ = receiver.stop();
            return;
        };
        let until = Instant::now() + Duration::from_secs(25);
        while receiver.frames.load(Ordering::Relaxed) < 10 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
            // (An encoder that pushed while Nida did not listen — the
            // silent call still held — was refused, and has gone: it
            // pushes again.)
            if matches!(pushed.try_wait(), Ok(Some(_))) {
                std::thread::sleep(Duration::from_millis(200));
                match push() {
                    Ok(again) => pushed = again,
                    Err(_) => break,
                }
            }
        }
        let frames = receiver.frames.load(Ordering::Relaxed);
        let _ = pushed.kill();
        let _ = pushed.wait();
        let last = receiver.stop();
        drop(silent);
        assert!(frames >= 10, "{frames} frames of the encoder's push");
        let last = last.expect("a picture");
        assert_eq!((last.width, last.height), (320, 180));
    }

    /// An RTMP input set to Listen on an address where an RTMP server of
    /// this Mac's own is serving: every build before called the address
    /// (it never listened) and so pulled that server's stream, and showed
    /// it. It is called still, and shows: by the server's own address, and
    /// by the all-zeros one the tab comes with (called first, listened on
    /// only when nobody takes the call).
    #[test]
    fn an_rtmp_listener_whose_port_a_server_has_pulls_from_it_as_before() {
        for host in ["127.0.0.1", "0.0.0.0"] {
            a_server_here_is_pulled_from(host);
        }
    }

    fn a_server_here_is_pulled_from(host: &str) {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let address = format!("rtmp://127.0.0.1:{port}/live/stream");
        // A server of one stream, for whoever calls.
        let serve = || {
            std::process::Command::new("ffmpeg")
                .args(["-hide_banner", "-loglevel", "error", "-re", "-f", "lavfi"])
                .args(["-i", "testsrc2=size=320x180:rate=25", "-t", "20"])
                .args(["-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency"])
                .args(["-g", "25", "-pix_fmt", "yuv420p", "-f", "flv", "-listen", "1"])
                .arg(&address)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
        };
        let Ok(mut server) = serve() else {
            return;
        };
        // (Serving: seen listening — not by calling it, which a server of
        // one caller would take for its viewer, nor by binding its port.)
        let serving = || {
            std::process::Command::new("lsof")
                .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN"])
                .output()
                .is_ok_and(|out| out.stdout.len() > 1)
        };
        let until = Instant::now() + Duration::from_secs(8);
        while !serving() && Instant::now() < until {
            // (Gone before it served: nothing to pull, and no test of it.)
            assert!(
                !matches!(server.try_wait(), Ok(Some(_))),
                "the server of the test ended before it served"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        if !serving() {
            let _ = server.kill();
            let _ = server.wait();
            panic!("the server of the test never listened on {port}");
        }
        let receiver = Receiving::listening(&format!("rtmp://{host}:{port}/live/stream"));
        let until = Instant::now() + Duration::from_secs(15);
        while receiver.frames.load(Ordering::Relaxed) < 10 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        let frames = receiver.frames.load(Ordering::Relaxed);
        let last = receiver.stop();
        let _ = server.kill();
        let _ = server.wait();
        assert!(frames >= 10, "{frames} frames of the server's stream, called at {host}");
        let last = last.expect("a picture");
        assert_eq!((last.width, last.height), (320, 180));
    }

    /// The inputs of one address share one receiver, read one way: the way
    /// the address is in the show. (Max5, 9 Dec 2026: a camera's address
    /// first added as an RTMP input that listens, then as the RTSP camera
    /// it is, was given the first one's receiver, which never connected —
    /// both are the camera's own stream now.)
    #[test]
    fn the_inputs_of_one_address_share_its_receiver() {
        let Ok(context) = crate::renderer::context::GpuContext::new_headless() else {
            return;
        };
        let mut streams = StreamManager::new();
        // (Nobody answers there.)
        let camera = "rtsp://127.0.0.1:9/live_stream";
        let listen = StreamProtocol::Rtmp { mode: RtmpMode::Listen };
        assert_eq!(streams.in_use_as(camera), None);
        let first = streams.start_receive(camera, listen, &context.device).unwrap();
        assert_eq!(streams.in_use_as(camera), Some(&StreamProtocol::Hls), "the camera it is");
        assert!(!streams.receiver_listens(first));
        assert_eq!(streams.start_receive(camera, StreamProtocol::Hls, &context.device), Some(first));
        // One address asked two ways: its receiver as it is, for both (an
        // input ADDED so is refused before — see the app's test).
        let address = "srt://127.0.0.1:9";
        let call = StreamProtocol::Srt { mode: SrtMode::Caller };
        let one = streams.start_receive(address, call.clone(), &context.device).unwrap();
        let other = streams.start_receive(
            address,
            StreamProtocol::Srt { mode: SrtMode::Listener },
            &context.device,
        );
        assert_eq!(other, Some(one));
        assert_eq!(streams.in_use_as(address), Some(&call));
        // Taken off, it is in use no more, and the next is read as asked.
        streams.stop_receive(one);
        assert_eq!(streams.in_use_as(address), None);
        let again = streams
            .start_receive(address, StreamProtocol::Srt { mode: SrtMode::Listener }, &context.device)
            .unwrap();
        assert_ne!(again, one);
        assert!(streams.receiver_listens(again));
        for receiver in [first, again] {
            streams.stop_receive(receiver);
        }
    }

    #[test]
    fn build_srt_url_caller() {
        let url = build_srt_url("srt://192.168.1.100:9000", SrtMode::Caller);
        assert_eq!(url, "srt://192.168.1.100:9000?mode=caller");
    }

    #[test]
    fn build_srt_url_listener() {
        let url = build_srt_url("srt://:9000", SrtMode::Listener);
        assert_eq!(url, "srt://:9000?mode=listener");
    }

    #[test]
    fn build_srt_url_with_existing_params() {
        let url = build_srt_url("srt://host:9000?latency=0", SrtMode::Caller);
        assert_eq!(url, "srt://host:9000?latency=0&mode=caller");
    }

    #[test]
    fn build_srt_url_localhost_default_port() {
        let url = build_srt_url("srt://127.0.0.1:9001", SrtMode::Caller);
        assert_eq!(url, "srt://127.0.0.1:9001?mode=caller");
    }

    #[test]
    fn build_srt_url_listener_wildcard() {
        let url = build_srt_url("srt://:9001", SrtMode::Listener);
        assert_eq!(url, "srt://:9001?mode=listener");
    }

    #[test]
    fn build_srt_url_multiple_existing_params() {
        let url = build_srt_url(
            "srt://host:9000?latency=0&passphrase=test",
            SrtMode::Listener,
        );
        assert_eq!(
            url,
            "srt://host:9000?latency=0&passphrase=test&mode=listener"
        );
    }

    #[test]
    fn stream_protocol_rtmp_serialization() {
        let protocol = StreamProtocol::Rtmp {
            mode: RtmpMode::Pull,
        };
        let json = serde_json::to_string(&protocol).unwrap();
        let deserialized: StreamProtocol = serde_json::from_str(&json).unwrap();
        assert_eq!(protocol, deserialized);
    }

    #[test]
    fn rtmp_mode_display() {
        assert_eq!(RtmpMode::Pull.to_string(), "Pull");
        assert_eq!(RtmpMode::Listen.to_string(), "Listen");
    }

    #[test]
    fn rtmp_mode_serialization_roundtrip() {
        let pull = RtmpMode::Pull;
        let listen = RtmpMode::Listen;
        let pull_json = serde_json::to_string(&pull).unwrap();
        let listen_json = serde_json::to_string(&listen).unwrap();
        assert_eq!(serde_json::from_str::<RtmpMode>(&pull_json).unwrap(), pull);
        assert_eq!(
            serde_json::from_str::<RtmpMode>(&listen_json).unwrap(),
            listen
        );
    }
}
