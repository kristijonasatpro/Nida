//! GPU rendering — mixer render, output windows, frame timing.

use super::VardaApp;
use crate::mixer::Mixer;
use crate::notifications::NotificationSystem;
use crate::renderer::context::{OutputSource, SurfaceRenderInfo};
use crate::surface::ContentMapping;

/// Kind of file dialog to open.
#[derive(Debug, Clone, Copy)]
pub enum FileDialogKind {
    Image,
    Video,
}

/// Correlates a spawned deck load with the target its requester recorded.
///
/// Deliberately opaque: a load outlives the frame that requested it, so any
/// position captured at spawn time may name a different entity by the time the
/// deck is ready. The requester keeps `token → channel UUID` and resolves the
/// UUID on completion. See [`/spec/api-addressing.md`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DeckLoadToken(pub usize);

/// Result from a completed file dialog (sent from background thread).
/// Supports multi-select: `paths` may contain one or more files.
///
/// The target channel is held by UUID, not index: the dialog runs on a
/// background thread while the UI stays live, so the channel list can change
/// between opening the dialog and picking a file. No channel means a new
/// input for each file, as vMix's Add Input makes them.
#[derive(Debug)]
pub struct FileDialogResult {
    pub kind: FileDialogKind,
    pub channel_uuid: Option<String>,
    pub paths: Vec<std::path::PathBuf>,
}

/// Result from a background deck load (sent from a spawned thread).
/// Contains a ready-to-use Deck that just needs mixer insertion + egui texture registration.
pub struct DeckLoadResult {
    /// Echoed back verbatim from the spawn request; only the requester can
    /// interpret it.
    pub token: DeckLoadToken,
    pub deck: anyhow::Result<crate::deck::Deck>,
    pub name: String,
}

/// A file to load as a deck.
pub enum DeckFile {
    Image(std::path::PathBuf),
    Video(std::path::PathBuf),
    Shader(Box<crate::isf::ISFShader>),
}

/// Mutable external delivery sinks the headless render loop feeds frames and
/// audio into. Bundled so the render helper stays under the argument-count lint
/// while each manager remains a disjoint `&mut` borrow of `VardaApp`.
struct HeadlessDeliverySinks<'a> {
    ndi_manager: &'a mut crate::ndi::NdiManager,
    #[cfg(target_os = "macos")]
    syphon_manager: &'a mut crate::syphon::SyphonManager,
    audio_manager: &'a mut crate::audio::AudioManager,
    audio_mix: &'a crate::audio_mix::AudioEngine,
    notifications: &'a mut crate::notifications::NotificationSystem,
    /// Master render rate, resolved through `encoder_fps` so an uncapped stage
    /// still names a real number. Used to reopen an ffmpeg output on the SRT
    /// reconnect path — it must match what `cmd_start_output` used, or a
    /// reconnected stream would be timed differently from the one it replaced —
    /// and to declare the NDI sender's frame rate.
    encoder_fps: u32,
    /// When this frame was drawn: what a recording or stream times it by
    /// (see `VardaApp::frame_drawn`).
    drawn: std::time::Instant,
}

/// Deactivate a headless output and tell the operator. A log line alone is
/// not enough: the gray inactive dot is easy to miss mid-show.
fn stop_headless_output(
    name: &str,
    active: &mut bool,
    notifications: &mut NotificationSystem,
    reason: impl Into<String>,
) {
    let reason = reason.into();
    log::error!("{reason}");
    *active = false;
    notifications.error(format!("Output '{name}' stopped: {reason}"));
}

/// The frame-wide inputs every destination resolves against.
///
/// Bundled because they always travel together and are all borrowed for the
/// same frame: the mixer's composited output, the bus feeds resolved once at
/// the top of the frame, and the domemaster view when one exists.
struct FrameSources<'a> {
    mixer: &'a crate::mixer::Mixer,
    bus_feeds: &'a std::collections::HashMap<String, crate::app::BusFeed>,
    domemaster_view: Option<&'a wgpu::TextureView>,
    /// These pictures as their code values, for a screen that draws one at
    /// another size than it is (see `as_coded_where_scaled`).
    copies: &'a super::screen_copies::ScreenCopies,
}

/// What LED feeds need each frame beyond the sources: the master's size (a
/// bus's region is a share of it) and the test cards.
struct LedFrame<'a> {
    master: [u32; 2],
    cards: &'a crate::renderer::led_card::LedCards,
    /// The outputs' own test cards (calibration `Projector`).
    output_cards: &'a crate::renderer::led_card::OutputCards,
    /// Whether any output blends its edges (see `blends_edges`): then
    /// every surface is drawn as it is, on every output.
    blends_edges: bool,
}

/// One LED screen ready to draw: where it lands in the feed (fractions) and
/// what it samples.
struct LedDraw<'a> {
    quad: [[f32; 2]; 4],
    rect: [f32; 4],
    uv_scale: [f32; 2],
    uv_offset: [f32; 2],
    view: &'a wgpu::TextureView,
    /// Whether `view` holds code values (see `as_coded_where_scaled`).
    coded: bool,
    uuid: &'a str,
}

impl LedDraw<'_> {
    fn info(&self) -> SurfaceRenderInfo<'_> {
        SurfaceRenderInfo {
            uuid: self.uuid,
            content_view: self.view,
            coded: self.coded,
            vertices: &self.quad,
            extra_contours: &[],
            bounding_box: self.rect,
            uv_scale: self.uv_scale,
            uv_offset: self.uv_offset,
            warp_mode: None,
            overlap_zones: crate::renderer::edge_blend::SurfaceOverlapZones::default(),
            hole_uv_contours: Vec::new(),
        }
    }

    fn desc<'b>(
        &'b self,
        no_zones: &'b crate::renderer::edge_blend::SurfaceOverlapZones,
    ) -> crate::renderer::blit::PolygonDrawDesc<'b> {
        let [x, y, w, h] = self.rect;
        crate::renderer::blit::PolygonDrawDesc {
            content_view: self.view,
            uv_scale: self.uv_scale,
            uv_offset: self.uv_offset,
            homography: None,
            overlap_zones: no_zones,
            coded: self.coded,
            vertices: crate::renderer::blit::PolygonBlitPipeline::triangulate_verts(
                &self.quad, x, y, w, h,
            ),
            mask_uuid: self.uuid,
            mask_uv_contours: Vec::new(),
        }
    }
}

impl VardaApp {
    /// Tell every stream input to stop (a quit: see `stream::ended_within`).
    pub fn stop_stream_inputs(&mut self) {
        self.external_io.stream_manager.stop_all();
    }

    /// Spawn background threads to create decks from file paths and shaders.
    /// Each thread creates a full Deck (CPU decode + GPU upload) and sends
    /// the result via the channel. The render loop polls for completed decks.
    /// `pending` is incremented per-spawn and decremented when each thread completes.
    // Args map directly to the independent inputs a deck load needs; bundling them
    // would only add an ephemeral struct with no shared invariant.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_deck_loads(
        sender: &std::sync::mpsc::Sender<DeckLoadResult>,
        context: &crate::renderer::context::GpuContext,
        pending: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
        render_width: u32,
        render_height: u32,
        images: Vec<(DeckLoadToken, std::path::PathBuf)>,
        videos: Vec<(DeckLoadToken, std::path::PathBuf)>,
        shaders: Vec<(DeckLoadToken, crate::isf::ISFShader)>,
    ) {
        use crate::deck::Deck;
        use std::sync::atomic::Ordering;

        for (token, path) in images {
            let tx = sender.clone();
            let ctx = context.clone();
            let counter = pending.clone();
            let w = render_width;
            let h = render_height;
            counter.fetch_add(1, Ordering::Relaxed);
            std::thread::spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let name = path
                        .file_name()
                        .and_then(|f| f.to_str())
                        .unwrap_or("image")
                        .to_string();
                    let deck = Deck::new_from_image(&ctx, &path, w, h);
                    (name, deck)
                }));
                let (name, deck) = match result {
                    Ok((name, deck)) => (name, deck),
                    Err(_) => (
                        "image".to_string(),
                        Err(anyhow::anyhow!("panic loading image deck")),
                    ),
                };
                let _ = tx.send(DeckLoadResult { token, deck, name });
                counter.fetch_sub(1, Ordering::Relaxed);
            });
        }

        for (token, path) in videos {
            let tx = sender.clone();
            let ctx = context.clone();
            let counter = pending.clone();
            let w = render_width;
            let h = render_height;
            counter.fetch_add(1, Ordering::Relaxed);
            std::thread::spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let name = path
                        .file_name()
                        .and_then(|f| f.to_str())
                        .unwrap_or("video")
                        .to_string();
                    let deck = Deck::new_from_video(&ctx, &path, w, h);
                    (name, deck)
                }));
                let (name, deck) = match result {
                    Ok((name, deck)) => (name, deck),
                    Err(_) => (
                        "video".to_string(),
                        Err(anyhow::anyhow!("panic loading video deck")),
                    ),
                };
                let _ = tx.send(DeckLoadResult { token, deck, name });
                counter.fetch_sub(1, Ordering::Relaxed);
            });
        }

        for (token, shader) in shaders {
            let tx = sender.clone();
            let ctx = context.clone();
            let counter = pending.clone();
            let w = render_width;
            let h = render_height;
            counter.fetch_add(1, Ordering::Relaxed);
            std::thread::spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let name = shader.name();
                    let deck = if shader.metadata.is_compute() {
                        Deck::new_from_compute_shader(&ctx, shader, w, h)
                    } else {
                        Deck::new(&ctx, shader, w, h)
                    };
                    (name, deck)
                }));
                let (name, deck) = match result {
                    Ok((name, deck)) => (name, deck),
                    Err(_) => (
                        "shader".to_string(),
                        Err(anyhow::anyhow!("panic loading shader deck")),
                    ),
                };
                let _ = tx.send(DeckLoadResult { token, deck, name });
                counter.fetch_sub(1, Ordering::Relaxed);
            });
        }
    }

    /// A frame starts, `start_delay` after the refresh that called for it
    /// (when a screen's refresh starts frames). See [`super::frame_parts`].
    pub fn frame_begin(&mut self, start_delay: Option<std::time::Duration>) {
        self.frame_stats
            .parts
            .begin(std::time::Instant::now(), start_delay);
    }

    /// This frame was called for by the screen's refresh at `at` (none when
    /// a timer starts frames): what moves by whole frames moves on by it.
    pub fn set_frame_refresh_at(&mut self, at: Option<std::time::Instant>) {
        use crate::renderer::present_trace::{host_seconds_of, Step, TRACE};
        self.frame_stats.refresh_at = at;
        if TRACE.recording() {
            let refresh = at.map(host_seconds_of);
            let number = self.frame_stats.frame_count;
            TRACE.note("", 0, Step::Frame { number, refresh });
        }
    }

    /// When the frame the mixer drew last was drawn, as the recording and
    /// stream will time it — for tests.
    #[doc(hidden)]
    pub fn frame_drawn_at(&self) -> Option<std::time::Instant> {
        self.frame_stats.drawn_at
    }

    /// When this frame was drawn, for the encoders that time frames by it: the
    /// refresh it was drawn for, else now — and now too when that refresh is
    /// long past, so a display clock that stopped ticking cannot hold every
    /// frame of a recording to one moment.
    fn frame_drawn(&self) -> std::time::Instant {
        let now = std::time::Instant::now();
        self.frame_stats
            .refresh_at
            .filter(|at| now.saturating_duration_since(*at) < std::time::Duration::from_millis(100))
            .unwrap_or(now)
    }

    /// `took` spent on `part` of this frame.
    pub fn frame_part(&mut self, part: &str, took: std::time::Duration) {
        self.frame_stats.parts.add(part, took);
    }

    /// The frame is done: its parts are kept, and it is logged if slow.
    pub fn frame_end(&mut self) {
        #[allow(clippy::cast_precision_loss)]
        let frame_ms = if self.target_fps > 0 {
            1000.0 / self.target_fps as f32
        } else {
            1000.0 / 60.0
        };
        self.frame_stats
            .parts
            .end(std::time::Instant::now(), frame_ms);
    }

    /// Frames a second over the last frames, each given as its own rate (one
    /// over the time since the frame before it): how many there were, over
    /// the time they took. Not the mean of their rates, which it was: that
    /// reads high as soon as frames come unevenly — a frame 25 ms after the
    /// one before and the next 8 ms after it are sixty a second, and their
    /// own rates, 40 and 125, average 82. A show under load read above its
    /// own rate, and the more the worse its frames were paced.
    pub(crate) fn frames_a_second(rates: &std::collections::VecDeque<f32>) -> f32 {
        let (frames, took) = rates
            .iter()
            .filter(|rate| rate.is_finite() && **rate > 0.0)
            .fold((0_u32, 0.0_f32), |(frames, took), rate| (frames + 1, took + 1.0 / rate));
        if took > 0.0 {
            #[allow(clippy::cast_precision_loss)]
            let frames = frames as f32;
            frames / took
        } else {
            0.0
        }
    }

    /// One more frame, `dt` seconds after the one before: its time is kept
    /// for the pacing figures, and the rate shown worked out anew from the
    /// last sixty frames. A gap of a second or more is a pause — a launch, a
    /// dialog — not a frame: it is kept among the intervals (the figures
    /// leave it out themselves) and is not in the rate, which it would hold
    /// down for the sixty frames after it.
    pub(crate) fn note_frame_time(&mut self, dt: f32) {
        if self.frame_stats.intervals.len() >= super::PACING_FRAMES {
            self.frame_stats.intervals.pop_front();
        }
        self.frame_stats.intervals.push_back(dt * 1000.0);
        if dt > 0.0 && dt < 1.0 {
            self.frame_stats.fps_history.push_back(1.0 / dt);
            if self.frame_stats.fps_history.len() > 60 {
                self.frame_stats.fps_history.pop_front();
            }
            self.frame_stats.fps_smoothed = Self::frames_a_second(&self.frame_stats.fps_history);
        }
    }

    /// Update frame timing (FPS measurement) and system stats. Call once per frame before any work.
    pub fn update_frame_timing(&mut self) {
        let now = std::time::Instant::now();
        let dt = now
            .duration_since(self.frame_stats.last_frame_instant)
            .as_secs_f32();
        self.frame_stats.last_frame_instant = now;
        // Sampled here, at the top of the frame, so the tally covers a whole
        // previous frame — including the output, preview, and present submits
        // that happen after the mixer is done.
        self.frame_stats.last_frame_submits = self.context.submits.take();
        // When the command buffers since ran on the GPU — the control
        // window's too, submitted from the main thread.
        let runs = crate::renderer::gpu_time::take_runs(&self.context.queue);
        trace_gpu_runs(&runs);
        self.frame_stats.gpu_time.add(now, runs);
        self.finish_present_trace();
        self.frame_stats.frame_count = self.frame_stats.frame_count.wrapping_add(1);
        if self.frame_stats.frame_count.is_multiple_of(120) {
            log::debug!(
                "[PERF] frame | submits={} fps={:.1}",
                self.frame_stats.last_frame_submits,
                self.frame_stats.fps_smoothed,
            );
        }
        self.note_frame_time(dt);
        self.frame_stats.frame_time_secs = now
            .duration_since(self.frame_stats.start_instant)
            .as_secs_f64();
        self.frame_stats.system_monitor.update();
    }

    /// Write the present trace once its time is up (see `TracePresents`).
    fn finish_present_trace(&self) {
        use crate::renderer::context::UnifiedOutput;
        let fps = if self.target_fps > 0 {
            self.target_fps
        } else {
            60
        };
        let frame_ms = 1000.0 / f64::from(fps);
        let outputs = || {
            self.output
                .outputs
                .iter()
                .filter_map(|output| match output {
                    UnifiedOutput::Window(window) => Some(window.trace_info()),
                    // A Blackmagic output's device refreshes at its format's rate.
                    UnifiedOutput::Headless(h) => h.decklink.as_ref().map(|device| {
                        crate::renderer::present_trace::OutputInfo {
                            name: h.name.clone(),
                            display: None,
                            refresh_ms: device.refresh_ms,
                            follows_clock: false,
                            frame_hold: None,
                        }
                    }),
                })
                .collect()
        };
        // Written on a thread of its own, which logs it.
        let writing = crate::renderer::present_trace::TRACE.finish_if_due(
            &self.frame_stats.clock,
            frame_ms,
            outputs,
        );
        drop(writing);
    }

    /// Collect all analyzer scalar values from all decks into a flat lookup table.
    fn collect_analyzer_values(&self) -> crate::modulation::AnalyzerValues {
        let mut vals = crate::modulation::AnalyzerValues::default();
        for ch in self.mixer.channels() {
            for slot in &ch.decks {
                let deck_id = slot.deck.uuid();
                for (analyzer_type, snapshot) in slot.deck.analyzers.all_snapshots() {
                    for (name, value) in &snapshot.scalars {
                        vals.insert(
                            deck_id.to_owned(),
                            analyzer_type.clone(),
                            name.clone(),
                            *value,
                        );
                    }
                }
            }
        }
        vals
    }

    /// Render the mixer frame: update cameras, NDI, Syphon, collect audio, render mixer.
    /// This performs all GPU work that doesn't need the surface texture.
    pub fn render_mixer_frame(&mut self) {
        // The shader Main's chosen transition needs, compiled the first
        // frame it is chosen (the library is the app's, not the mixer's).
        if let Some((transition, name)) = self.mixer.main_transition_shader_wanted() {
            let shader = self.registry.get(name).cloned();
            if let Err(e) = self
                .mixer
                .set_main_transition_shader(&self.context, transition, shader)
            {
                log::warn!(
                    "Main's {} transition could not be made ({e}): it fades instead",
                    transition.name()
                );
            }
        }
        // Sound follows the scene as this frame starts: new or removed clips,
        // what is on air, devices coming and going.
        self.update_audio_mix();
        // Surface a one-time notice for any deck whose ping-pong RAM cache was
        // truncated (hit the memory cap). The supported path for full-length
        // reverse on heavy/long/high-res clips is to pre-transcode to HAP.
        let truncated: Vec<(String, String)> = self
            .mixer
            .channels()
            .iter()
            .flat_map(|ch| ch.decks.iter())
            .filter_map(|slot| {
                slot.deck
                    .playback_snapshot()
                    .filter(|s| s.pingpong_cache_truncated)
                    .map(|_| {
                        (
                            slot.deck.uuid().to_string(),
                            slot.deck.source_name().to_string(),
                        )
                    })
            })
            .collect();
        for (uuid, name) in truncated {
            self.session.notifications.notify_once(
                format!("pingpong_truncated:{uuid}"),
                crate::notifications::NotificationLevel::Warning,
                format!(
                    "Deck '{name}': reverse playback truncated (cache full). \
                     Transcode to HAP for full-length reverse."
                ),
            );
        }

        // How strongly each channel shows, to know which cameras are needed:
        // in Main mode what is on Main, fading or overlaid, not the layered
        // mix's crossfader.
        let effective_opacities = self.mixer.channel_weights();

        // Collect camera IDs needed by visible channels. Watched channels — cued
        // previews and anything a bus has on air or staged — are included even
        // at zero opacity so their live camera inputs keep advancing while
        // off-air. See /spec/channel-preview.md.
        let mut needed_camera_ids = std::collections::HashSet::new();
        let mut needed_capture_ids = std::collections::HashSet::new();
        // A presenter view needs its PowerPoint input's capture, wanted or not.
        let show_captures: std::collections::HashMap<String, crate::screen_capture::CaptureId> =
            self.mixer
                .channels()
                .iter()
                .flat_map(|ch| &ch.decks)
                .filter_map(|slot| {
                    let state = slot.deck.screen_capture.as_ref()?;
                    state
                        .presentation
                        .as_ref()
                        .map(|_| (slot.deck.uuid().to_string(), state.capture_id))
                })
                .collect();
        // Counted over every deck, not just the visible ones: this is what the
        // capture manager reconciles its sessions against, so an off-air deck
        // must still count as a holder.
        let mut capture_holders: std::collections::HashMap<crate::screen_capture::CaptureId, u32> =
            std::collections::HashMap::new();
        // How each camera's pictures are read into colours, as its decks say
        // (see `CameraManager::set_colours`).
        let mut camera_colours = std::collections::HashMap::new();
        let mut camera_names = std::collections::HashMap::new();
        let mut camera_latencies = std::collections::HashMap::new();
        // What each camera's picture is coded as, a LUT file named in full
        // (see `CameraManager::set_profiles`).
        let mut camera_profiles = std::collections::HashMap::new();
        let luts = self.session.workspace.luts_dir();
        let mut watched = self.watched_channels();
        // (And those a still is asked of, for this frame: their cameras'
        // and captures' pictures are this frame's too — see
        // `stills_wanted`.)
        for channel in self.stills_wanted() {
            if !watched.contains(&channel) {
                watched.push(channel);
            }
        }
        for (ch_idx, channel) in self.mixer.channels().iter().enumerate() {
            let visible = effective_opacities.get(ch_idx).copied().unwrap_or(0.0) > 0.0;
            // A channel shown as a tile in the control window is drawn now
            // and then (see `Mixer::tile_previews`): its camera stays live.
            // So does one shown in another as a layer of it (a tap).
            let wanted = visible || watched.contains(&ch_idx) || self.ui_tiles || channel.tapped;
            for slot in &channel.decks {
                if let Some(cap_id) = slot.deck.screen_capture_id() {
                    *capture_holders.entry(cap_id).or_default() += 1;
                }
                // A Slides input's talks on and coming hold their shows'
                // captures.
                let talk_captures = slot
                    .deck
                    .slides()
                    .map(crate::deck::slides::Slides::capture_ids)
                    .unwrap_or_default();
                for cap_id in &talk_captures {
                    *capture_holders.entry(*cap_id).or_default() += 1;
                }
                // Wanted or not: a talk started while its Slides input is off
                // air (a camera on, the next speaker coming up) takes over
                // only once its picture is there, so its capture keeps coming.
                needed_capture_ids.extend(talk_captures.iter().copied());
                if let Some(cam_id) = slot.deck.camera_id() {
                    camera_colours.insert(cam_id, slot.deck.camera_colour);
                    camera_names.insert(cam_id, slot.deck.source_name().to_string());
                    camera_latencies.insert(cam_id, slot.deck.camera_lowest_latency);
                    camera_profiles.insert(cam_id, lut_in_full(&slot.deck.camera_profile, &luts));
                }
                // The arrangement knows more than the current opacity does: it
                // knows this deck is about to be needed, or that it will not be
                // for the next forty minutes. See /spec/deck-residency.md.
                let deck_wanted = match slot.source_demand {
                    crate::arrangement::SourceDemand::Needed => true,
                    crate::arrangement::SourceDemand::Idle => false,
                    crate::arrangement::SourceDemand::Unscheduled => wanted,
                };
                if !deck_wanted {
                    continue;
                }
                if let Some(cam_id) = slot.deck.camera_id() {
                    needed_camera_ids.insert(cam_id);
                }
                if let Some(cap_id) = slot.deck.screen_capture_id() {
                    needed_capture_ids.insert(cap_id);
                }
                if let Some(id) = slot
                    .deck
                    .presenter()
                    .and_then(|p| show_captures.get(p.follows()))
                {
                    needed_capture_ids.insert(*id);
                }
            }
        }

        // Stop any capture whose last deck is gone. A deck dropped outside
        // `remove_deck` — scene diff, undo, truncated or removed channel —
        // never released its session, leaving the capture thread grabbing and
        // downscaling frames for the rest of the session.
        self.screen_capture_manager
            .reconcile_holders(&capture_holders);
        // Display inputs a show has by their number alone: said.
        self.warn_captures_by_name();

        // A camera missing when the show opened is picked up once it is here.
        self.reconcile_cameras();
        self.follow_lower_third_lists();
        // PowerPoint inputs: shows opened, closed, their windows captured;
        // presenter views told where their shows are.
        self.reconcile_presentations();
        // Web talks: pages opened, captured and closed.
        self.reconcile_web_talks();
        self.feed_presenters();
        // macOS camera effects change a camera's picture on air: say so.
        // A camera whose frames come far slower than it was opened at (a
        // USB 2 link): said, every couple of seconds looked at.
        if self
            .camera_rates_at
            .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(2))
        {
            self.camera_rates_at = Some(std::time::Instant::now());
            self.camera_rates.retain(|id, _| camera_names.contains_key(id));
            for (id, name) in &camera_names {
                let Some(signal) = self.camera_manager.signal(*id) else {
                    continue;
                };
                if self.camera_rates.entry(*id).or_default().look(signal.fps, signal.opened_fps) {
                    let text = crate::camera::slow_camera_warning(
                        name.trim_start_matches(|c: char| !c.is_alphanumeric()).trim(),
                        signal.fps,
                        signal.opened_fps.unwrap_or_default(),
                    );
                    log::warn!("{text}");
                    self.session.notifications.warn(text);
                }
            }
        }
        if let Some(effects) = self.camera_manager.poll_video_effects() {
            let text = crate::camera::video_effects_warning(&effects);
            log::warn!("{text}");
            self.session.notifications.warn(text);
        }
        self.camera_manager.set_colours(&camera_colours);
        self.camera_manager.set_lowest_latencies(&camera_latencies);
        self.camera_manager.set_profiles(&camera_profiles);
        // Each camera's and capture's frame is picked by when this show
        // frame is due on screen (see `crate::frame_picker`).
        let show_at = self.frame_stats.refresh_at.map_or_else(
            crate::host_clock::host_seconds,
            crate::host_clock::host_seconds_of,
        );
        // Update only needed camera frames
        self.camera_manager
            .update_selective(&self.context, &needed_camera_ids, show_at);
        self.check_atem_setup();

        // Upload screen-capture frames for visible/cued decks only. An
        // invisible capture deck costs nothing, which is what makes a
        // self-capture deck safe to leave in a scene.
        self.screen_capture_manager
            .update_selective(&self.context, &needed_capture_ids, show_at);

        // Update NDI receiver frames
        self.external_io
            .ndi_manager
            .update(&self.context.device, &self.context.queue);

        // Periodic Syphon re-discovery + late-bind of deferred decks (~1×/sec).
        // Removes the start/stop-ordering dependency: a producer that joins or
        // restarts after Varda is picked up automatically.
        #[cfg(target_os = "macos")]
        self.reconcile_syphon();

        // Update Syphon client frames
        #[cfg(target_os = "macos")]
        self.external_io
            .syphon_manager
            .update(&self.context.device, &self.context.queue);

        // Update stream receiver frames
        let made = self
            .external_io
            .stream_manager
            .update(&self.context.device, &self.context.queue);
        // (A picture of more than eight bits, made from its planes.)
        if !made.is_empty() {
            self.context.submit(made);
        }
        // …and say what turned: a stream that stopped looks live for as
        // long as its last picture stays up.
        for news in self.external_io.stream_manager.take_news() {
            use crate::stream::StreamNews;
            match news {
                StreamNews::Stopped { url } => self.notify_error(format!(
                    "Stream '{url}' stopped sending: its last picture stays up till it is back"
                )),
                StreamNews::Back { url } => self.notify_info(format!("Stream '{url}' is back")),
                StreamNews::CannotConnect { url, why } => {
                    self.notify_error(format!("Stream '{url}' cannot connect: {why}"));
                }
            }
        }

        // Pump HTML (Servo) instances and upload their frames
        self.external_io
            .html_manager
            .update(&self.context.device, &self.context.queue);

        // Upload depth-sensor frames (off-render-thread capture; this only
        // does the GPU texture upload). See spec/depth-sensors.md.
        self.depth_manager.update(&self.context.queue);

        // A presenter view shows its PowerPoint input's slide, straight from
        // that input's capture.
        let shows: std::collections::HashMap<String, crate::screen_capture::CaptureId> = self
            .mixer
            .channels()
            .iter()
            .flat_map(|ch| &ch.decks)
            .filter_map(|slot| {
                let state = slot.deck.screen_capture.as_ref()?;
                state
                    .presentation
                    .as_ref()
                    .map(|_| (slot.deck.uuid().to_string(), state.capture_id))
            })
            .collect();

        // A presenter view of a Slides input shows that input's picture —
        // drawn before it this frame (see `Mixer::prepare_taps`).
        let slides_pictures: std::collections::HashMap<String, (wgpu::TextureView, (u32, u32))> =
            self.mixer
                .channels()
                .iter()
                .flat_map(|ch| &ch.decks)
                .filter(|slot| slot.deck.slides().is_some())
                .map(|slot| {
                    let size = (slot.deck.texture.width(), slot.deck.texture.height());
                    (
                        slot.deck.uuid().to_string(),
                        (slot.deck.output_view().clone(), size),
                    )
                })
                .collect();

        // Router/UI edits land on the deck: capture settings changed go
        // down to the capture threads here, once, and each input has what
        // its capture runs with.
        self.send_capture_settings();
        self.size_captures_as_drawn();
        for channel in self.mixer.channels_mut() {
            for slot in &mut channel.decks {
                if let Some(presenter) = slot.deck.presenter_mut() {
                    presenter.slide = shows
                        .get(presenter.follows())
                        .and_then(|id| {
                            let view = self.screen_capture_manager.texture_view(*id)?.clone();
                            Some((view, self.screen_capture_manager.resolution(*id)?))
                        })
                        .or_else(|| slides_pictures.get(presenter.follows()).cloned());
                }
                // A Slides input's talks on and coming: each capture's picture,
                // once it has one — until then the talk is not ready, and what
                // is on stays on.
                if let Some(slides) = slot.deck.slides_mut() {
                    let captures = &self.screen_capture_manager;
                    slides.for_each_deck_mut(|deck| {
                        let Some(id) = deck.screen_capture_id() else {
                            return;
                        };
                        if let Some((w, h)) = captures.resolution(id) {
                            deck.set_external_source_size(w, h);
                        }
                        deck.external_source_view = captures
                            .has_picture(id)
                            .then(|| captures.texture_view(id).cloned())
                            .flatten();
                    });
                }
                if let Some(kind) = slot.deck.external_source_kind() {
                    use crate::deck::ExternalSourceKind;
                    slot.deck.external_source_view = match kind {
                        ExternalSourceKind::Camera(cam_id) => {
                            // A device set to another size mid-show sends
                            // pictures of that size: the deck follows.
                            if let Some((w, h)) = self.camera_manager.resolution(cam_id) {
                                slot.deck.set_external_source_size(w, h);
                            }
                            self.camera_manager.texture_view(cam_id).cloned()
                        }
                        ExternalSourceKind::Ndi(idx) => {
                            // Known once its first picture comes: 4:3,
                            // portrait or 16:10 is not stretched to 16:9.
                            if let Some((w, h)) =
                                self.external_io.ndi_manager.receiver_dimensions(idx)
                            {
                                slot.deck.set_external_source_size(w, h);
                            }
                            self.external_io.ndi_manager.texture_view(idx).cloned()
                        }
                        #[cfg(target_os = "macos")]
                        ExternalSourceKind::Syphon(idx) => {
                            self.external_io.syphon_manager.texture_view(idx).cloned()
                        }
                        #[cfg(not(target_os = "macos"))]
                        ExternalSourceKind::Syphon(_) => None,
                        ExternalSourceKind::Srt(idx)
                        | ExternalSourceKind::Hls(idx)
                        | ExternalSourceKind::Dash(idx)
                        | ExternalSourceKind::Rtmp(idx) => {
                            // At the stream's own size, once its first
                            // picture says it: not stretched to 16:9.
                            if let Some((w, h)) =
                                self.external_io.stream_manager.receiver_dimensions(idx)
                            {
                                slot.deck.set_external_source_size(w, h);
                            }
                            self.external_io.stream_manager.texture_view(idx).cloned()
                        }
                        ExternalSourceKind::Html(idx) => {
                            self.external_io.html_manager.texture_view(idx).cloned()
                        }
                        ExternalSourceKind::ScreenCapture(id) => {
                            // A crop or target resize reallocates the shared
                            // texture, so the deck's source dimensions are
                            // pushed down each frame rather than fixed at open.
                            if let Some((w, h)) = self.screen_capture_manager.resolution(id) {
                                slot.deck.set_external_source_size(w, h);
                            }
                            self.screen_capture_manager.texture_view(id).cloned()
                        }
                        // Taps own no device, so the mixer resolves them all at
                        // once in `prepare_taps` below.
                        ExternalSourceKind::Tap => None,
                        ExternalSourceKind::DepthSensor(id) => {
                            // Depth decks read the R16Uint depth view + RGB view
                            // and reproject via the point-cloud pass rather than
                            // blitting a single RGBA texture.
                            let depth = self.depth_manager.depth_view(id).cloned();
                            slot.deck.depth_rgb_view = self.depth_manager.rgb_view(id).cloned();
                            slot.deck.depth_intrinsics = self.depth_manager.intrinsics(id);
                            slot.deck.depth_source_size = self.depth_manager.resolution(id);
                            depth
                        }
                    };
                    // A screen or window captured is drawn from its code
                    // values (see `Deck::external_source_coded_view`), and
                    // so is a camera — a capture box with a laptop on it is
                    // the same kind of picture (see
                    // `CameraManager::coded_view`). Nothing else is, nor a
                    // PowerPoint show's capture.
                    slot.deck.external_source_coded_view = match kind {
                        ExternalSourceKind::ScreenCapture(id)
                            if slot.deck.draws_its_capture_coded() =>
                        {
                            self.screen_capture_manager.coded_view(id).cloned()
                        }
                        ExternalSourceKind::Camera(id) => {
                            self.camera_manager.coded_view(id).cloned()
                        }
                        _ => None,
                    };
                    // And which picture that is, where the source says: a
                    // screen or window standing still is not put together
                    // again (see `Deck::external_source_picture`).
                    slot.deck.external_source_picture = match kind {
                        ExternalSourceKind::ScreenCapture(id) => {
                            self.screen_capture_manager.picture(id)
                        }
                        _ => None,
                    };
                }

                // Shader decks with a `depth_sensor` preprocessor read the same
                // shared sensor textures, but convert them via their own GPU
                // passes rather than reprojecting a point cloud. The manager
                // lives here, so the views are pushed down once per frame — the
                // deck layer never reaches up into a device.
                // See spec/depth-sensor-preprocessor.md.
                if let Some(state) = &mut slot.deck.depth_prepro {
                    let id = state.sensor_id;
                    state.input = match (
                        self.depth_manager.depth_view(id),
                        self.depth_manager.rgb_view(id),
                        self.depth_manager.frame_generation(id),
                    ) {
                        (Some(depth), Some(rgb), Some(generation)) => {
                            Some(crate::deck::DepthPreprocessInput {
                                depth_view: depth.clone(),
                                rgb_view: rgb.clone(),
                                generation,
                                frame_dt: self.depth_manager.frame_dt(id).unwrap_or(1.0 / 30.0),
                                connected: self.depth_manager.is_connected(id),
                            })
                        }
                        _ => None,
                    };
                }
            }
        }

        // A layer that shows a bus shows the picture the bus had the frame
        // before, kept by the output stage (see `bus_tap`): handed to the
        // mixer here. Nothing is, in a show with no such layer.
        if self.mixer.tapped_buses().is_empty() {
            self.mixer
                .set_bus_taps(std::collections::HashMap::new(), Vec::new());
        } else {
            let buses = &self.production_buses;
            let kept = self.output.bus_taps.views(|bus| buses.contains(bus));
            let names = self.bus_labels();
            self.mixer.set_bus_taps(kept, names);
        }

        // Runs after the binding loop but still before any deck renders, which
        // is the window in which a tap can be swapped safely.
        // See spec/program-tap.md.
        self.mixer.prepare_taps(&self.context);

        // Collect audio values for modulation
        let audio_values = {
            let mut av = crate::modulation::AudioValues::default();
            for id in self.audio_manager.active_source_ids() {
                if let Some(data) = self.audio_manager.get_data(id) {
                    av.sources.insert(
                        id,
                        crate::modulation::AudioSourceValues {
                            fft: data.fft.clone(),
                            level: data.level,
                            sample_rate: data.sample_rate,
                        },
                    );
                }
            }
            av
        };

        let mut primary_audio = self.audio_manager.get_primary_data().clone();

        // Override audio BPM/beat with clock-resolved values (MIDI > OSC > Audio)
        let clock = self.input.clock_manager.state();
        if clock.active {
            primary_audio.bpm = Some(clock.bpm);
            primary_audio.time_since_beat = clock.beat_phase * (60.0 / clock.bpm);
        }

        // Collect analyzer scalar values from all decks
        let analyzer_values = self.collect_analyzer_values();

        let inputs = crate::mixer::FrameInputs {
            audio_data: &primary_audio,
            audio_values: &audio_values,
            analyzer_values: &analyzer_values,
            beat_time: self.input.clock_manager.beat_time(),
            transport: self.transport.sample(),
            // The wall paces a live show.
            free_run_time: None,
        };

        let target_fps = self.target_fps;
        // The show's rate as frames really come, for the recordings' and
        // streams' timelines: a take at a whole share of it is placed by the
        // show's own frames.
        let cadence = self.frame_cadence.unwrap_or(target_fps);
        crate::renderer::subprocess::set_show_fps(cadence);
        // Lower thirds sent to buses drawn for each bus's names area.
        self.prepare_lower_third_targets();
        let mut watched = self.watched_channels();
        // (And those a still is asked of, for this frame: see
        // `stills_wanted`.)
        for channel in self.stills_wanted() {
            if !watched.contains(&channel) {
                watched.push(channel);
            }
        }
        self.mixer.decks_shown_alone = self.decks_shown_alone();
        // Those only staged on a bus's Preview are kept ready, not drawn
        // every frame (see `Mixer::kept_ready`) — where Main shows what it
        // is given. In the layered mixer an input at no weight can still
        // show through the one over it: there, as before, every frame.
        self.mixer.kept_ready = if self.mixer.mix_mode() == crate::mixer::MixMode::Program {
            self.staged_channels()
        } else {
            Vec::new()
        };
        self.mixer.tile_previews = self.ui_tiles;
        self.mixer.tile_channels.clone_from(&self.tile_channels);
        // A frame that started late is laid to the tiles drawn before it:
        // they give way (see `Mixer::frame_started_late`).
        self.mixer.frame_started_late =
            super::started_late(&self.frame_stats.intervals, target_fps);
        self.mixer.frames_in_flight = self.frames_in_flight;
        self.mixer.previewed_decks.clone_from(&self.previewed_decks);
        // The refresh is taken by the mixer: when the frame was drawn is kept
        // for the outputs first, or the recording timed every frame by when
        // its readback was started — a few milliseconds later each time, by
        // however long the mixer took — and repeated one and left out the
        // next, a pair a second (a laptop, 2026-10-03).
        let drawn = self.frame_drawn();
        self.frame_stats.drawn_at = Some(drawn);
        // Numbered for the takes at a share of the show's rate, which count
        // its frames rather than time them (see `subprocess::Grid`).
        crate::renderer::subprocess::note_frame_drawn(drawn, cadence);
        self.mixer.frame_timing = crate::mixer::FrameTiming {
            refresh_at: self.frame_stats.refresh_at.take(),
            held: self.frames_follow_a_screen(),
        };
        let drawn = self
            .mixer
            .render(&self.context, &inputs, target_fps, &watched);
        if let Err(e) = &drawn {
            log::error!("Failed to render mixer: {e}");
        }
        // The stills asked for since the last frame are of this one, now
        // that it is drawn — or of none, if it could not be.
        self.begin_stills(drawn.is_ok());

        self.report_gpu_faults();
        self.report_arrangement_blackout();
    }

    /// Tell the performer when the arrangement is driving the output to nothing.
    ///
    /// Correct-and-idle looks exactly like broken on a screen, so the state is
    /// named rather than left to be inferred. Reported on the transition only:
    /// a deliberate blackout is legitimate and must not produce a toast every
    /// frame it lasts. See /spec/transport.md § Black-output detection.
    fn report_arrangement_blackout(&mut self) {
        let blacked_out = self.mixer.arrangement_blacked_out();
        if blacked_out && !self.arrangement_blackout_reported {
            self.session.notifications.warn(
                "The arrangement is holding every deck it drives at zero. \
                 If this is not intentional, check the transport position \
                 against your regions."
                    .to_string(),
            );
        }
        self.arrangement_blackout_reported = blacked_out;
    }

    /// Surface quarantined decks to the performer, and drain anything the GPU
    /// error guard caught that no deck owned.
    ///
    /// Toasts are keyed per deck so a shader failing every frame reports once
    /// rather than burying the notification history.
    /// See spec/error-handling.md § Shader Errors.
    fn report_gpu_faults(&mut self) {
        let quarantined: Vec<(String, String, String)> = self
            .mixer
            .channels()
            .iter()
            .flat_map(|ch| ch.decks.iter())
            .filter_map(|slot| {
                slot.deck.gpu_error().map(|err| {
                    (
                        slot.deck.uuid().to_string(),
                        slot.deck.source_name().to_string(),
                        err.to_string(),
                    )
                })
            })
            .collect();

        for (uuid, name, error) in quarantined {
            self.session.notifications.notify_once(
                format!("gpu_fault:{uuid}"),
                crate::notifications::NotificationLevel::Error,
                format!("'{name}' disabled — GPU error. Deck frozen; the rest of the show is unaffected. {error}"),
            );
        }

        // Faults raised outside any deck (channel/master effect chains, output
        // compositing). Nothing to quarantine, but they must not vanish.
        for fault in self.context.errors.take_faults() {
            if fault.context.is_none() {
                self.session.notifications.notify_once(
                    format!("gpu_fault_global:{}", fault.message),
                    crate::notifications::NotificationLevel::Error,
                    format!("GPU error: {}", fault.message),
                );
            }
        }
    }

    /// Render content to all outputs (windowed + headless) using the surface
    /// layout. Each output window's presenter puts its frame on its screen
    /// (see `renderer::presenter::Presenter`).
    pub fn render_outputs(&mut self) {
        self.draw_outputs();
    }

    /// The NDI senders no output names any more — its output closed, or
    /// sending under another name now — are destroyed (see
    /// `NdiManager::keep_senders`). A stopped output keeps its sender, silent,
    /// as before; so does one waiting to be made. (The stream's output and
    /// the recording's are never NDI.)
    fn let_unnamed_ndi_senders_go(&mut self) {
        use crate::renderer::context::OutputTarget;
        use crate::scene::OutputTargetConfig;

        let (outputs, waiting) = (&self.output.outputs, &self.output.pending_output_creates);
        self.external_io.ndi_manager.keep_senders(|name| {
            outputs.iter().any(|output| {
                matches!(output.target(), OutputTarget::NdiSend { sender_name } if sender_name == name)
            }) || waiting.iter().any(|config| {
                matches!(&config.target, OutputTargetConfig::NdiSend { sender_name } if sender_name == name)
            })
        });
    }

    /// Render content to all outputs (windowed + headless) using the surface
    /// layout, handing the windows' frames to their presenters.
    pub fn draw_outputs(&mut self) {
        let t_prep = std::time::Instant::now();
        // Before anything borrows the context: these may start the stream's
        // or the recording's encoder again.
        self.poll_stream();
        self.poll_recording();
        self.poll_blackmagic_outputs();
        self.let_unnamed_ndi_senders_go();
        for output in &mut self.output.outputs {
            if let crate::renderer::context::UnifiedOutput::Window(window) = output {
                window.clock_display = self.frame_stats.clock_display;
            }
        }
        let context = &self.context;

        // Resolved once per frame, before any destination renders, so every
        // output following a bus sees the same on-air content this frame.
        let mut bus_feeds = self.bus_feeds();
        let names_areas = self.bus_names_areas();

        // Prepare sub-mixes for any Channels(...) sources: a surface's own, or
        // the master with layers hidden that a bus puts on air.
        {
            let mut seen: std::collections::HashSet<Vec<usize>> = std::collections::HashSet::new();
            let mut sub_mix_sources: Vec<Vec<usize>> = Vec::new();
            let bus_sources = bus_feeds.values().flat_map(|f| f.picture.sources());
            for source in self
                .output
                .surface_manager
                .surfaces
                .iter()
                .map(|s| &s.source)
                .chain(bus_sources)
            {
                if let OutputSource::Channels(indices) = source {
                    let mut sorted = indices.clone();
                    sorted.sort_unstable();
                    sorted.dedup();
                    if seen.insert(sorted.clone()) {
                        sub_mix_sources.push(sorted);
                    }
                }
            }
            self.mixer.prepare_sub_mixes(&sub_mix_sources, context);
        }

        // Prepare tonemapped copies for any Channel(idx) sources — a surface's
        // own, or one a bus puts on air — so a channel looks the same on every
        // screen it reaches, and as it does in the main output.
        {
            let mut channel_indices: Vec<usize> = Vec::new();
            let mut seen = std::collections::HashSet::new();
            let bus_sources = bus_feeds.values().flat_map(|f| f.picture.sources());
            for source in self
                .output
                .surface_manager
                .surfaces
                .iter()
                .map(|s| &s.source)
                .chain(bus_sources)
            {
                if let OutputSource::Channel(idx) = source {
                    if seen.insert(*idx) {
                        channel_indices.push(*idx);
                    }
                }
            }
            if !channel_indices.is_empty() {
                self.mixer
                    .prepare_channel_tonemaps(&channel_indices, &self.context);
            }
        }

        let render_aspect = self.render_width as f32 / self.render_height.max(1) as f32;
        let mixer = &self.mixer;

        // Guarantee the black source actually reads black: one 1x1 clear,
        // the first frame.
        if !mixer.black_source_cleared() {
            let mut encoder =
                self.context
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("Black source clear"),
                    });
            mixer.clear_black_source(&mut encoder);
            self.context.submit(Some(encoder.finish()));
        }

        // Buses mid-`AUTO` fade into targets of their own, after the tonemapped
        // channel copies they read are ready.
        self.output.bus_dissolves.render(
            context,
            (self.render_width, self.render_height),
            &mut bus_feeds,
            |source| Self::resolve_direct(mixer, source, None),
            mixer.black_view(),
        );
        // Lower thirds sent to buses, drawn over what each shows — its
        // dissolve too.
        let overlays = super::state::lower_thirds::live_bus_overlays(
            mixer,
            &self.production_buses,
            &names_areas,
            (self.render_width, self.render_height),
        );
        self.output.bus_overlays.render(
            context,
            (self.render_width, self.render_height),
            &mut bus_feeds,
            |source| Self::resolve_direct(mixer, source, None),
            mixer.black_view(),
            &overlays,
        );
        // The picture of each bus some layer shows, whole now — a dissolve
        // and its lower thirds with it — kept for the mixer's next frame.
        {
            let tapped = mixer.tapped_buses();
            let sizes = if tapped.is_empty() {
                std::collections::HashMap::new()
            } else {
                self.production_buses
                    .picture_sizes((self.render_width, self.render_height))
            };
            self.output.bus_taps.render(
                context,
                &bus_feeds,
                &sizes,
                &tapped,
                |source| Self::resolve_direct(mixer, source, None),
                mixer.black_view(),
            );
        }

        // Run domemaster renderer if enabled (content rotation is updated each frame via set_content_rotation)
        let domemaster_view = if let Some(dome) = &self.output.domemaster {
            if dome.enabled {
                dome.update_params(&self.context.queue);
                dome.render(&self.context, mixer.composite_view());
                Some(dome.output_view())
            } else {
                None
            }
        } else {
            None
        };

        let blends_edges = Self::blends_edges(self.output.outputs.iter().map(|output| {
            match output {
                crate::renderer::context::UnifiedOutput::Window(w) => {
                    (w.edge_blend_mode, &w.edge_blend, w.surface_assignments.as_slice())
                }
                crate::renderer::context::UnifiedOutput::Headless(h) => {
                    (h.edge_blend_mode, &h.edge_blend, h.surface_assignments.as_slice())
                }
            }
        }));
        // Every picture is this frame's now: those some screen draws scaled
        // are copied as their code values (see `screen_copies`) — and those
        // a recording, a stream or another plain output will, asked for
        // here, before the copies are made.
        for outputs in [
            &self.output.outputs,
            &self.streaming.output,
            &self.recording.output,
        ] {
            Self::ask_for_plain_outputs(
                &self.output.screen_copies,
                outputs,
                |source| Self::resolve_source(mixer, source, domemaster_view, &bus_feeds),
                &bus_feeds,
                blends_edges,
                [self.render_width, self.render_height],
            );
        }
        self.output.screen_copies.make(context, |source| {
            Self::resolve_source(mixer, source, domemaster_view, &bus_feeds)
        });

        self.output.led_cards.prepare(
            &self.context.device,
            &self.context.queue,
            self.output.outputs.iter().filter_map(|o| o.led()),
        );
        // Each output showing its test card has it at its own pixels.
        {
            use crate::renderer::context::{CalibrationMode, UnifiedOutput};
            use crate::renderer::led_card::WantedCard;
            let wanted: Vec<WantedCard> = self
                .output
                .outputs
                .iter()
                .enumerate()
                .filter_map(|(index, o)| match o {
                    UnifiedOutput::Window(w)
                        if w.calibration_mode == CalibrationMode::Projector =>
                    {
                        let (width, height) =
                            w.rotation.effective_dimensions(w.size.width, w.size.height);
                        Some(WantedCard {
                            uuid: w.uuid.clone(),
                            name: w.name.clone(),
                            size: [width, height],
                            index,
                        })
                    }
                    UnifiedOutput::Headless(h)
                        if h.calibration_mode == CalibrationMode::Projector =>
                    {
                        Some(WantedCard {
                            uuid: h.uuid.clone(),
                            name: h.name.clone(),
                            size: [h.width, h.height],
                            index,
                        })
                    }
                    _ => None,
                })
                .collect();
            self.output.output_cards.prepare(
                &self.context.device,
                &self.context.queue,
                wanted.into_iter(),
            );
        }
        let led = LedFrame {
            master: [self.render_width, self.render_height],
            cards: &self.output.led_cards,
            output_cards: &self.output.output_cards,
            blends_edges,
        };
        self.frame_stats.parts.add("outputs prep", t_prep.elapsed());
        self.frame_stats.windows_presented = false;
        let hold = self.frame_hold_secs();
        let period = 1.0 / f64::from(self.target_fps.max(1));
        for output in &mut self.output.outputs {
            if let crate::renderer::context::UnifiedOutput::Window(window) = output {
                window.frame_period = period;
                // Held only on a screen refreshing faster than the show (see
                // `OutputWindow::holds_frames`).
                let hold = hold.filter(|_| window.holds_frames(period));
                if window.frame_hold != hold {
                    crate::renderer::context::set_frame_hold(&window.surface, hold);
                    window.frame_hold = hold;
                }
            }
        }
        for output in &mut self.output.outputs {
            match output {
                crate::renderer::context::UnifiedOutput::Window(output) => {
                    let t_window = std::time::Instant::now();
                    let presents = output.presents;
                    Self::render_window_output(
                        output,
                        context,
                        &FrameSources {
                            mixer,
                            bus_feeds: &bus_feeds,
                            domemaster_view,
                            copies: &self.output.screen_copies,
                        },
                        &self.output.surface_manager,
                        &self.output.calibration_textures,
                        render_aspect,
                        &led,
                    );
                    self.frame_stats.windows_presented |= output.presents > presents;
                    // Drawing the picture; and the last present's wait for a
                    // frame to draw into, made after the engine was handed
                    // back (see `take_present_jobs`).
                    let parts = &mut self.frame_stats.parts;
                    parts.add(&format!("{} draw", output.name), t_window.elapsed());
                    parts.add(&format!("{} acquire", output.name), output.last_acquire);
                }
                crate::renderer::context::UnifiedOutput::Headless(_) => {
                    // Headless rendering handled separately (needs &mut for subprocess)
                }
            }
        }

        // Render headless outputs (needs &mut self for subprocess feeding)
        let drawn = self
            .frame_stats
            .drawn_at
            .take()
            .unwrap_or_else(std::time::Instant::now);
        let sinks = HeadlessDeliverySinks {
            ndi_manager: &mut self.external_io.ndi_manager,
            #[cfg(target_os = "macos")]
            syphon_manager: &mut self.external_io.syphon_manager,
            audio_manager: &mut self.audio_manager,
            audio_mix: &self.audio_mix,
            notifications: &mut self.session.notifications,
            encoder_fps: crate::app::state::encoder_fps(self.target_fps),
            drawn,
        };
        let t_headless = std::time::Instant::now();
        Self::render_headless_outputs_inner(
            &mut self.output.outputs,
            context,
            &FrameSources {
                mixer,
                bus_feeds: &bus_feeds,
                domemaster_view,
                copies: &self.output.screen_copies,
            },
            &self.output.surface_manager,
            sinks,
            &led,
        );
        self.frame_stats
            .parts
            .add("headless outputs", t_headless.elapsed());

        // The stream renders like a headless output, kept off the list.
        let sinks = HeadlessDeliverySinks {
            ndi_manager: &mut self.external_io.ndi_manager,
            #[cfg(target_os = "macos")]
            syphon_manager: &mut self.external_io.syphon_manager,
            audio_manager: &mut self.audio_manager,
            audio_mix: &self.audio_mix,
            notifications: &mut self.session.notifications,
            encoder_fps: crate::app::state::encoder_fps(self.target_fps),
            drawn,
        };
        let t_headless = std::time::Instant::now();
        Self::render_headless_outputs_inner(
            &mut self.streaming.output,
            context,
            &FrameSources {
                mixer,
                bus_feeds: &bus_feeds,
                domemaster_view,
                copies: &self.output.screen_copies,
            },
            &self.output.surface_manager,
            sinks,
            &led,
        );
        self.frame_stats.parts.add("stream", t_headless.elapsed());

        // And the recording.
        let sinks = HeadlessDeliverySinks {
            ndi_manager: &mut self.external_io.ndi_manager,
            #[cfg(target_os = "macos")]
            syphon_manager: &mut self.external_io.syphon_manager,
            audio_manager: &mut self.audio_manager,
            audio_mix: &self.audio_mix,
            notifications: &mut self.session.notifications,
            encoder_fps: crate::app::state::encoder_fps(self.target_fps),
            drawn,
        };
        let t_headless = std::time::Instant::now();
        Self::render_headless_outputs_inner(
            &mut self.recording.output,
            context,
            &FrameSources {
                mixer,
                bus_feeds: &bus_feeds,
                domemaster_view,
                copies: &self.output.screen_copies,
            },
            &self.output.surface_manager,
            sinks,
            &led,
        );
        self.frame_stats
            .parts
            .add("recording", t_headless.elapsed());
    }

    fn render_window_output(
        output: &mut crate::renderer::context::OutputWindow,
        context: &crate::renderer::context::GpuContext,
        frame: &FrameSources<'_>,
        surface_manager: &crate::surface::SurfaceManager,
        calibration_textures: &[(wgpu::Texture, wgpu::TextureView)],
        render_aspect: f32,
        led: &LedFrame<'_>,
    ) {
        use crate::renderer::context::CalibrationMode;

        let (mixer, bus_feeds, domemaster_view) =
            (frame.mixer, frame.bus_feeds, frame.domemaster_view);
        // Projector calibration: one full-frame test card over the whole output,
        // bypassing surface geometry/warp (physical projector alignment).
        if output.calibration_mode == CalibrationMode::Projector {
            // Its own card, at its pixels — the shared one until that is made.
            let card = led
                .output_cards
                .view(&output.uuid)
                .or_else(|| calibration_textures.first().map(|(_, view)| view));
            if let Some(card) = card {
                output.render(context, card);
                output.request_redraw();
                return;
            }
        }
        // An LED feed: each screen at its own pixels, in place of surfaces.
        if let Some(layout) = output.led.clone() {
            let pixels = output
                .rotation
                .effective_dimensions(output.size.width, output.size.height);
            // (A window shows no transparency.)
            let draws = Self::led_draws(&layout, frame, led, pixels, true);
            let infos: Vec<SurfaceRenderInfo<'_>> = draws.iter().map(LedDraw::info).collect();
            output.render_surfaces(context, &infos);
            output.request_redraw();
            return;
        }
        // Surfaces calibration: each surface shows a colored test card through its warp.
        let surfaces_cal = output.calibration_mode == CalibrationMode::Surfaces;
        // A bus's own screen keeps the bus's shape (see `bus_screen_fitted`):
        // each surface as it is drawn here, where that is not as it is.
        let pixels = output
            .rotation
            .effective_dimensions(output.size.width, output.size.height);
        let fitted = Self::bus_screens_fitted(
            &surface_manager.surfaces,
            Self::draws_as_they_are(surfaces_cal, led.blends_edges, &output.surface_assignments),
            bus_feeds,
            render_aspect,
            pixels,
        );
        if surface_manager.surfaces.is_empty() {
            // No stage geometry, so the window is the whole canvas and the
            // master's shape is the only thing that can define the picture.
            // Surfaces below are user-placed and carry their own aspect.
            // (Fitted into a window of another size than Main's, Main's copy
            // as code values is what is filtered: see `as_coded_where_scaled`.)
            let fit = crate::renderer::context::aspect_fit_rect(render_aspect, pixels.0, pixels.1);
            let (view, coded) = Self::as_coded_where_scaled(
                frame,
                &OutputSource::Master,
                mixer.composite_view(),
                ([1.0, 1.0], [0.0, 0.0]),
                fit,
                pixels,
            );
            output.render_fit(context, view, coded, render_aspect);
        } else if !output.surface_assignments.is_empty() {
            // Draw in global stacking order (surface-manager Vec order, index 0 =
            // bottom), not per-assignment order — see 8i.12. For each surface, find
            // its enabled assignment on this output.
            let render_infos: Vec<SurfaceRenderInfo<'_>> = surface_manager
                .surfaces
                .iter()
                .zip(&fitted)
                .filter_map(|(surface, fitted)| {
                    let surface = fitted.as_ref().unwrap_or(surface);
                    let (ai, assignment) = output
                        .surface_assignments
                        .iter()
                        .enumerate()
                        .find(|(_, a)| a.enabled && a.surface_uuid == surface.uuid)?;
                    let bb = surface.bounding_box();
                    let content_view = if surfaces_cal && !calibration_textures.is_empty() {
                        &calibration_textures[ai % calibration_textures.len()].1
                    } else {
                        Self::resolve_source(mixer, &surface.source, domemaster_view, bus_feeds)?
                    };
                    let (uv_scale, uv_offset) = if surfaces_cal {
                        ([1.0, 1.0], [0.0, 0.0])
                    } else {
                        Self::surface_uv(&surface.source, surface.content_mapping, &bb, bus_feeds)
                    };
                    // (A plain rectangle that draws its picture at another
                    // size than it is filters the picture's copy as code
                    // values — in a show that blends no edges: where two
                    // surfaces overlap, both are to be filtered one way.)
                    let (content_view, coded) = if surfaces_cal
                        || led.blends_edges
                        || !Self::drawn_as_a_rectangle(surface)
                    {
                        (content_view, false)
                    } else {
                        Self::as_coded_where_scaled(
                            frame,
                            &surface.source,
                            content_view,
                            (uv_scale, uv_offset),
                            [bb.x, bb.y, bb.width, bb.height],
                            pixels,
                        )
                    };
                    Some(SurfaceRenderInfo {
                        uuid: &surface.uuid,
                        content_view,
                        coded,
                        vertices: &surface.vertices,
                        extra_contours: &surface.extra_contours,
                        bounding_box: [bb.x, bb.y, bb.width, bb.height],
                        uv_scale,
                        uv_offset,
                        warp_mode: surface.effective_warp(),
                        overlap_zones: assignment.overlap_zones.clone(),
                        hole_uv_contours: surface.hole_uv_contours(),
                    })
                })
                .collect();
            output.render_surfaces(context, &render_infos);
        } else {
            let render_infos: Vec<SurfaceRenderInfo<'_>> = surface_manager
                .surfaces
                .iter()
                .enumerate()
                .filter_map(|(si, surface)| {
                    let bb = surface.bounding_box();
                    let content_view = if surfaces_cal && !calibration_textures.is_empty() {
                        &calibration_textures[si % calibration_textures.len()].1
                    } else {
                        Self::resolve_source(mixer, &surface.source, domemaster_view, bus_feeds)?
                    };
                    let (uv_scale, uv_offset) = if surfaces_cal {
                        ([1.0, 1.0], [0.0, 0.0])
                    } else {
                        Self::surface_uv(&surface.source, surface.content_mapping, &bb, bus_feeds)
                    };
                    // (A plain rectangle that draws its picture at another
                    // size than it is filters the picture's copy as code
                    // values — in a show that blends no edges: where two
                    // surfaces overlap, both are to be filtered one way.)
                    let (content_view, coded) = if surfaces_cal
                        || led.blends_edges
                        || !Self::drawn_as_a_rectangle(surface)
                    {
                        (content_view, false)
                    } else {
                        Self::as_coded_where_scaled(
                            frame,
                            &surface.source,
                            content_view,
                            (uv_scale, uv_offset),
                            [bb.x, bb.y, bb.width, bb.height],
                            pixels,
                        )
                    };
                    Some(SurfaceRenderInfo {
                        uuid: &surface.uuid,
                        content_view,
                        coded,
                        vertices: &surface.vertices,
                        extra_contours: &surface.extra_contours,
                        bounding_box: [bb.x, bb.y, bb.width, bb.height],
                        uv_scale,
                        uv_offset,
                        warp_mode: surface.effective_warp(),
                        overlap_zones: crate::renderer::edge_blend::SurfaceOverlapZones::default(),
                        hole_uv_contours: surface.hole_uv_contours(),
                    })
                })
                .collect();
            output.render_surfaces(context, &render_infos);
        }
        output.request_redraw();
    }

    /// The screens of an LED feed as draws: each at its own pixels of the
    /// feed, sampling its part of Main or of its bus's region of the master.
    /// A screen whose bus shows nothing draws black; one showing test cards
    /// draws its card over its whole rectangle.
    ///
    /// `pixels` is the output's own size (as it is turned): a feed shown on
    /// a smaller window is drawn smaller, and a screen at its own pixels of
    /// the feed is then not at its own pixels of the window. A screen that
    /// so draws its picture at another size than it is filters the
    /// picture's copy as code values (see `as_coded_where_scaled`) — on an
    /// output that `shows_no_transparency`: the copy is of a picture as it
    /// shows, its colours as they are held, and an output that hands
    /// transparency on hands on colour weighted by it, which mixed as code
    /// values comes out dark where a picture's edge is soft.
    fn led_draws<'a>(
        layout: &'a crate::engine::value::led::LedLayout,
        frame: &FrameSources<'a>,
        led: &LedFrame<'a>,
        pixels: (u32, u32),
        shows_no_transparency: bool,
    ) -> Vec<LedDraw<'a>> {
        let [fw, fh] = layout.feed.map(|v| v.max(1) as f32);
        let quad = |[x, y, w, h]: [f32; 4]| [[x, y], [x + w, y], [x + w, y + h], [x, y + h]];
        layout
            .screens
            .iter()
            .filter_map(|screen| {
                if layout.test_card {
                    let [x, y, w, h] = screen.feed_rect().map(|v| v as f32);
                    let rect = [x / fw, y / fh, w / fw, h / fh];
                    return Some(LedDraw {
                        quad: quad(rect),
                        rect,
                        uv_scale: [1.0, 1.0],
                        uv_offset: [0.0, 0.0],
                        view: led.cards.view(&screen.uuid)?,
                        coded: false,
                        uuid: &screen.uuid,
                    });
                }
                let view = Self::resolve_source(
                    frame.mixer,
                    &screen.source,
                    frame.domemaster_view,
                    frame.bus_feeds,
                )?;
                // A bus's picture is its region of the master.
                let (region_scale, region_offset) = match &screen.source {
                    OutputSource::BusProgram(uuid) => frame
                        .bus_feeds
                        .get(uuid)
                        .map_or(([1.0, 1.0], [0.0, 0.0]), |f| (f.uv_scale, f.uv_offset)),
                    _ => ([1.0, 1.0], [0.0, 0.0]),
                };
                let picture = [0, 1]
                    .map(|i| (region_scale[i] * led.master[i] as f32).round().max(1.0) as u32);
                let placed = screen.placement(layout.feed, picture)?;
                let uv_scale = [0, 1].map(|i| placed.uv_scale[i] * region_scale[i]);
                let uv_offset =
                    [0, 1].map(|i| region_offset[i] + placed.uv_offset[i] * region_scale[i]);
                let (view, coded) = if shows_no_transparency {
                    Self::as_coded_where_scaled(
                        frame,
                        &screen.source,
                        view,
                        (uv_scale, uv_offset),
                        placed.dest,
                        pixels,
                    )
                } else {
                    (view, false)
                };
                Some(LedDraw {
                    quad: quad(placed.dest),
                    rect: placed.dest,
                    uv_scale,
                    uv_offset,
                    view,
                    coded,
                    uuid: &screen.uuid,
                })
            })
            .collect()
    }

    /// The picture a screen's draw reads, and whether it is code values:
    /// the copy as code values of what the screen names (see
    /// `screen_copies`) where the draw shows it at another size than it is
    /// or off its own pixels (`draws_scaled`), and the copy is there; else
    /// `view` itself. Asking is what has the copy made, from the outputs'
    /// next frame on.
    ///
    /// `uv` is the part of the picture drawn (scale, offset), `rect` where
    /// on the output (x, y, width, height, in fractions of it), `pixels` the
    /// output's size.
    fn as_coded_where_scaled<'a>(
        frame: &FrameSources<'a>,
        source: &OutputSource,
        view: &'a wgpu::TextureView,
        uv: ([f32; 2], [f32; 2]),
        rect: [f32; 4],
        pixels: (u32, u32),
    ) -> (&'a wgpu::TextureView, bool) {
        let picture = view.texture();
        if !Self::draws_scaled(uv, (picture.width(), picture.height()), rect, pixels) {
            return (view, false);
        }
        frame
            .copies
            .of(source)
            .map_or((view, false), |coded| (coded, true))
    }

    /// The part of its source's picture an output's plain draw shows —
    /// its picture over all of it: no LED layout, no surfaces — as a UV
    /// scale and offset: a bus's region of the master; all of anything else.
    fn plain_region(
        source: &OutputSource,
        bus_feeds: &std::collections::HashMap<String, crate::app::BusFeed>,
    ) -> ([f32; 2], [f32; 2]) {
        match source {
            OutputSource::BusProgram(uuid) => bus_feeds
                .get(uuid)
                .map_or(([1.0, 1.0], [0.0, 0.0]), |f| (f.uv_scale, f.uv_offset)),
            _ => ([1.0, 1.0], [0.0, 0.0]),
        }
    }

    /// Where a Blackmagic output's plain draw puts its picture in its
    /// format's frame (`fitted_in_format`); `None` for every other output:
    /// over all of it.
    fn plain_fit(
        h: &crate::renderer::context::HeadlessOutput,
        master: [u32; 2],
        region_scale: [f32; 2],
    ) -> Option<[f32; 4]> {
        matches!(
            h.target,
            crate::renderer::context::OutputTarget::DeckLink { .. }
        )
        .then(|| {
            crate::renderer::context::fitted_in_format(
                master,
                region_scale,
                h.rotation,
                h.width,
                h.height,
            )
        })
    }

    /// What an output's plain draw asks `draws_scaled` with: the part of it
    /// its picture is drawn on (`fitted`, or all of it) and its size, the
    /// way the picture lies (`as_turned`). `None` where it filters its
    /// picture's light whatever the size, on a screen's own terms: in a
    /// show that blends edges, and where it hands transparency on (see
    /// `HeadlessOutput::shows_no_transparency`).
    fn plain_draw(
        h: &crate::renderer::context::HeadlessOutput,
        blends_edges: bool,
        fitted: Option<[f32; 4]>,
    ) -> Option<([f32; 4], (u32, u32))> {
        let may = !blends_edges
            && crate::renderer::context::HeadlessOutput::shows_no_transparency(
                &h.target,
                &h.resolved_presentation,
            );
        may.then(|| {
            Self::as_turned(
                fitted.unwrap_or([0.0, 0.0, 1.0, 1.0]),
                (h.width, h.height),
                h.rotation,
            )
        })
    }

    /// Before the copies are made (`ScreenCopies::make`): each of `outputs`
    /// that will draw its picture plainly and at another size this frame —
    /// a recording or a stream at half the show's — asks for the picture's
    /// copy now, not as it is drawn, so that the first frame it sends on is
    /// filtered as every later one is. (Asked for as it was drawn, a take's
    /// first frame went into the file filtered as light, paler than all
    /// that followed.) `resolve` gives the picture a name stands for this
    /// frame, `master` the show's size.
    fn ask_for_plain_outputs<'a>(
        copies: &super::screen_copies::ScreenCopies,
        outputs: &[crate::renderer::context::UnifiedOutput],
        resolve: impl Fn(&OutputSource) -> Option<&'a wgpu::TextureView>,
        bus_feeds: &std::collections::HashMap<String, crate::app::BusFeed>,
        blends_edges: bool,
        master: [u32; 2],
    ) {
        use crate::renderer::context::{CalibrationMode, UnifiedOutput};
        for output in outputs {
            let UnifiedOutput::Headless(h) = output else {
                continue;
            };
            // (One showing its test card draws that, made at its pixels.)
            if !h.active
                || h.led.is_some()
                || !h.surface_assignments.is_empty()
                || h.calibration_mode == CalibrationMode::Projector
            {
                continue;
            }
            let Some(picture) = resolve(&h.source).map(wgpu::TextureView::texture) else {
                continue;
            };
            let region = Self::plain_region(&h.source, bus_feeds);
            let fitted = Self::plain_fit(h, master, region.0);
            let Some((rect, pixels)) = Self::plain_draw(h, blends_edges, fitted) else {
                continue;
            };
            if Self::draws_scaled(region, (picture.width(), picture.height()), rect, pixels) {
                copies.ask(&h.source);
            }
        }
    }

    /// A part of an output (x, y, width, height, in fractions of it) and
    /// the output's size, as the picture drawn there lies: turned a quarter
    /// by `rotation`, the picture's width runs down the output — and it is
    /// along the picture's own width and height that `draws_scaled` asks
    /// what size it is drawn at.
    pub(crate) fn as_turned(
        rect: [f32; 4],
        pixels: (u32, u32),
        rotation: crate::renderer::context::OutputRotation,
    ) -> ([f32; 4], (u32, u32)) {
        if rotation.swaps_dimensions() {
            ([rect[1], rect[0], rect[3], rect[2]], (pixels.1, pixels.0))
        } else {
            (rect, pixels)
        }
    }

    /// Whether a surface is drawn as the plain rectangle of its own box,
    /// its picture laid straight across it: four corners in their order, no
    /// further outline, and no warp but the one that follows the shape. Such
    /// a one draws every pixel of its picture at one size; a shaped, turned
    /// or warped one does not, and is left to filter the picture itself.
    fn drawn_as_a_rectangle(surface: &crate::surface::Surface) -> bool {
        let bb = surface.bounding_box();
        let corners = [
            [bb.x, bb.y],
            [bb.x + bb.width, bb.y],
            [bb.x + bb.width, bb.y + bb.height],
            [bb.x, bb.y + bb.height],
        ];
        surface.vertices.len() == 4
            && surface
                .vertices
                .iter()
                .zip(&corners)
                .all(|(v, c)| (v[0] - c[0]).abs() < 1e-6 && (v[1] - c[1]).abs() < 1e-6)
            && surface.extra_contours.is_empty()
            && (surface.warp_bound || surface.warp.is_none())
    }

    /// Whether a part of a picture `size` pixels big — `uv`: its scale and
    /// offset in the picture — drawn onto `rect` of an output of `pixels`
    /// (x, y, width, height, in fractions of it) is drawn at another size
    /// than it is, or between its own pixels: anything but each pixel of the
    /// part on one pixel of the output. (A part begun half a pixel in, put
    /// half a pixel in, is on its pixels: it is the two together that tell.)
    pub(crate) fn draws_scaled(
        uv: ([f32; 2], [f32; 2]),
        size: (u32, u32),
        rect: [f32; 4],
        pixels: (u32, u32),
    ) -> bool {
        let between = |v: f32| (v - v.round()).abs() > 1e-3;
        #[allow(clippy::cast_precision_loss)]
        let (size, pixels) = (
            [size.0 as f32, size.1 as f32],
            [pixels.0 as f32, pixels.1 as f32],
        );
        (0..2).any(|i| {
            let (texels, from) = (uv.0[i].abs() * size[i], uv.1[i] * size[i]);
            let (drawn, at) = (rect[2 + i] * pixels[i], rect[i] * pixels[i]);
            // Where the output's pixel `p` falls in the picture: at
            // `from + (p + ½ − at)`, or — mirrored — `from − (p + ½ − at)`.
            let phase = if uv.0[i] < 0.0 { from + at } else { from - at };
            (texels - drawn).abs() > 1e-3 || between(phase)
        })
    }

    /// Resolve a destination's configured source to the view it should show.
    ///
    /// `bus_feeds` maps a bus UUID to whatever that bus currently has on air,
    /// resolved once per frame by `VardaApp::bus_feeds`. A bus with nothing on
    /// air — black, unresolvable, or quarantined — is absent from the map and
    /// resolves to the black source rather than `None`: returning `None` would
    /// make the destination skip its blit and keep showing the previous frame,
    /// which is precisely what a black bus must not do.
    fn resolve_source<'a>(
        mixer: &'a Mixer,
        source: &OutputSource,
        domemaster_view: Option<&'a wgpu::TextureView>,
        bus_feeds: &'a std::collections::HashMap<String, crate::app::BusFeed>,
    ) -> Option<&'a wgpu::TextureView> {
        use crate::app::FeedPicture;

        let OutputSource::BusProgram(bus_uuid) = source else {
            return Self::resolve_direct(mixer, source, domemaster_view);
        };
        // One level only: a feed is always a concrete source or a rendered
        // dissolve, never another bus, so this cannot recurse.
        match bus_feeds.get(bus_uuid).map(|f| &f.picture) {
            Some(FeedPicture::Source(source)) => {
                Self::resolve_direct(mixer, source, domemaster_view)
            }
            Some(FeedPicture::Rendered(view)) => Some(view),
            // A dissolve nobody rendered this frame holds where it started.
            Some(FeedPicture::Dissolve { from, .. }) => Some(
                from.as_ref()
                    .and_then(|s| Self::resolve_direct(mixer, s, domemaster_view))
                    .unwrap_or_else(|| mixer.black_view()),
            ),
            None => Some(mixer.black_view()),
        }
    }

    /// Resolve a concrete (non-bus) source to its view.
    pub(crate) fn resolve_direct<'a>(
        mixer: &'a Mixer,
        source: &OutputSource,
        domemaster_view: Option<&'a wgpu::TextureView>,
    ) -> Option<&'a wgpu::TextureView> {
        match source {
            OutputSource::Master => Some(mixer.composite_view()),
            OutputSource::Channel(ch_idx) => mixer
                .get_tonemapped_channel_view(*ch_idx)
                .or_else(|| mixer.channels().get(*ch_idx).map(|ch| &ch.composite_view)),
            OutputSource::Channels(indices) => {
                let mut sorted = indices.clone();
                sorted.sort_unstable();
                sorted.dedup();
                mixer.get_sub_mix_view(&sorted)
            }
            OutputSource::Deck(ch_idx, deck_idx) => mixer
                .channels()
                .get(*ch_idx)
                .and_then(|ch| ch.decks.get(*deck_idx))
                .map(|slot| &slot.deck.texture_view),
            OutputSource::Domemaster => domemaster_view,
            // Buses are resolved by `resolve_source`; a feed never names one.
            OutputSource::BusProgram(_) => Some(mixer.black_view()),
        }
    }

    /// A bus's own screen as it is drawn on an output of `pixels` (as the
    /// output is turned): the bus whole, in its own shape, as large as fits,
    /// black around it — as a bus on a Blackmagic device is (see
    /// `fitted_in_format`), and a window with no surfaces. Its surface is the
    /// plain one covering the whole output that a bus card's **Screen:**
    /// picker makes (`cmd_show_bus_on_screen`), which was drawn — the bus's
    /// region with it — over the whole screen whatever the bus's shape: a
    /// 3840×1024 bus stretched over a 16:9 monitor.
    ///
    /// `None` where the surface is drawn as it is: one that follows no bus,
    /// one the operator shaped, warped or cut holes in, and a bus's own
    /// screen of the bus's very shape. `show_aspect` is the master's width
    /// over its height; a bus's shape is that by its region's share of it.
    pub(crate) fn bus_screen_fitted(
        surface: &crate::surface::Surface,
        bus_feeds: &std::collections::HashMap<String, crate::app::BusFeed>,
        show_aspect: f32,
        pixels: (u32, u32),
    ) -> Option<crate::surface::Surface> {
        const WHOLE: [[f32; 2]; 4] = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
        let OutputSource::BusProgram(bus) = &surface.source else {
            return None;
        };
        // (A warp that follows the shape — as every surface's does till the
        // operator sets one — follows the fitted shape too.)
        let plain = surface.vertices.as_slice() == WHOLE.as_slice()
            && surface.extra_contours.is_empty()
            && surface.hole_contours.is_empty()
            && (surface.warp_bound || surface.warp.is_none());
        if !plain {
            return None;
        }
        let share = bus_feeds.get(bus).map_or([1.0, 1.0], |feed| feed.uv_scale);
        let aspect = show_aspect * share[0] / share[1];
        let [x, y, wide, high] =
            crate::renderer::context::aspect_fit_rect(aspect, pixels.0, pixels.1);
        // (All of the output: the bus's very shape.)
        if (wide - 1.0).abs() < f32::EPSILON && (high - 1.0).abs() < f32::EPSILON {
            return None;
        }
        let mut drawn = surface.clone();
        drawn.vertices = vec![[x, y], [x + wide, y], [x + wide, y + high], [x, y + high]];
        Some(drawn)
    }

    /// Each of `surfaces` as an output of `pixels` draws it where that is
    /// not as it is: a bus's own screen, fitted (see `bus_screen_fitted`).
    /// None of them `as_they_are` — on an output showing its surfaces'
    /// calibration cards, and in a show that blends edges (see
    /// `blends_edges`).
    pub(crate) fn bus_screens_fitted(
        surfaces: &[crate::surface::Surface],
        as_they_are: bool,
        bus_feeds: &std::collections::HashMap<String, crate::app::BusFeed>,
        show_aspect: f32,
        pixels: (u32, u32),
    ) -> Vec<Option<crate::surface::Surface>> {
        surfaces
            .iter()
            .map(|surface| {
                if as_they_are {
                    return None;
                }
                Self::bus_screen_fitted(surface, bus_feeds, show_aspect, pixels)
            })
            .collect()
    }

    /// Whether an output draws its surfaces as they are, none fitted (see
    /// `bus_screens_fitted`): while it shows their calibration cards; in a
    /// show that `blends` edges (see `blends_edges`); and unless it is
    /// given ONE surface — a bus's own screen is a window of its own, made
    /// by the bus card's Screen picker. A window with more surfaces is a
    /// stage: a bus fitted there would bare what lies under it where its
    /// bars should be. (A window given none shows them all: a stage too.)
    pub(crate) fn draws_as_they_are(
        calibrating: bool,
        blends: bool,
        assignments: &[crate::renderer::context::SurfaceAssignment],
    ) -> bool {
        calibrating || blends || assignments.iter().filter(|a| a.enabled).count() != 1
    }

    /// Whether the show blends the edges of its outputs anywhere, `outputs`
    /// being each one's blend mode, ramps and assignments: an output set to
    /// work its blends out (Auto), a ramp set by hand, or a zone of an
    /// overlap on an assignment. Such a show's surfaces are laid out for
    /// its projectors — each fade for the surfaces as they are, on both
    /// sides of it, whichever output draws it — so none of them is drawn
    /// fitted on any output (see `bus_screen_fitted`): a ramp would fall in
    /// the bars, a zone on the wrong part of the picture.
    pub(crate) fn blends_edges<'a>(
        mut outputs: impl Iterator<
            Item = (
                crate::renderer::edge_blend::EdgeBlendMode,
                &'a crate::renderer::edge_blend::EdgeBlendConfig,
                &'a [crate::renderer::context::SurfaceAssignment],
            ),
        >,
    ) -> bool {
        outputs.any(|(mode, edges, assignments)| {
            mode == crate::renderer::edge_blend::EdgeBlendMode::Auto
                || edges.any_enabled()
                || assignments.iter().any(|a| a.overlap_zones.any_enabled())
        })
    }

    /// UV for a surface, letting a bus feed override the surface's own mapping.
    ///
    /// A bus declares which region of the master raster is its picture, so a
    /// destination showing that bus must sample exactly that region — the crop
    /// belongs to the bus, configured once, not to every destination that
    /// happens to show it. Surfaces sourcing anything else keep their own
    /// mapping unchanged.
    fn surface_uv(
        surface_source: &OutputSource,
        mapping: ContentMapping,
        bb: &crate::surface::BoundingBox,
        bus_feeds: &std::collections::HashMap<String, crate::app::BusFeed>,
    ) -> ([f32; 2], [f32; 2]) {
        if let OutputSource::BusProgram(uuid) = surface_source {
            return bus_feeds
                .get(uuid)
                .map_or(([1.0, 1.0], [0.0, 0.0]), |feed| {
                    (feed.uv_scale, feed.uv_offset)
                });
        }
        Self::compute_uv(mapping, bb)
    }

    fn compute_uv(
        mapping: ContentMapping,
        bb: &crate::surface::BoundingBox,
    ) -> ([f32; 2], [f32; 2]) {
        match mapping {
            ContentMapping::Fill => ([1.0, 1.0], [0.0, 0.0]),
            ContentMapping::Mapped => ([bb.width, bb.height], [bb.x, bb.y]),
        }
    }

    /// Refresh monitors from the event loop.
    pub fn refresh_monitors(&mut self, event_loop: &winit::event_loop::ActiveEventLoop) {
        let handles: Vec<_> = event_loop.available_monitors().collect();
        // Sizes read here, on the main thread: the engine thread publishes
        // them, and a screen asked for its size from another thread answers
        // through the main thread — which may be waiting for the engine.
        self.output.monitor_sizes = handles
            .iter()
            .map(winit::monitor::MonitorHandle::size)
            .collect();
        let names = super::monitors::names(&handles);
        // What macOS calls each screen, and what a name given to it is kept
        // by, asked here on the main thread too — this runs every frame, so
        // only when the screens change, or a second on (a rate changed).
        let screens: Vec<(String, (i32, i32))> = names
            .iter()
            .zip(&handles)
            .map(|(name, h)| {
                let p = h.position();
                (name.clone(), (p.x, p.y))
            })
            .collect();
        let due = self
            .output
            .screen_facts_at
            .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(1));
        if due || screens != self.output.screen_facts_for {
            if screens != self.output.screen_facts_for {
                super::screens::forget_panels();
            }
            self.output.screen_facts = super::screens::facts(&handles, &names);
            self.output.screen_facts_for = screens;
            self.output.screen_facts_at = Some(std::time::Instant::now());
        }
        self.output.cached_monitors = names.into_iter().zip(handles).collect();
        // Which screen each output window is on, read here on the main
        // thread for the engine thread, which may not ask the windows.
        for output in &mut self.output.outputs {
            if let crate::renderer::context::UnifiedOutput::Window(w) = output {
                w.note_screen();
            }
        }
        self.release_lost_displays();
        self.adopt_awaited_displays();
        self.put_back_strayed_outputs();
        self.follow_output_screens();
        self.warn_on_uneven_rates();
        // Only a running app with an event loop gets here — never the test
        // harness — so this holds the machine awake exactly while Varda runs.
        self.output.keep_awake.set(true);
        // Likewise, list sound devices only in a running app: enumeration
        // talks to the OS audio server, which a test engine has no use for.
        if !self.audio_devices_listed {
            self.audio_devices_listed = true;
            self.audio_mix.rescan_devices();
        }
    }

    /// Render all active headless outputs — readback + deliver frames.
    // `sinks` bundles `&mut` borrows used mutably here; a shared ref won't do.
    #[allow(clippy::needless_pass_by_value)]
    fn render_headless_outputs_inner(
        outputs: &mut [crate::renderer::context::UnifiedOutput],
        context: &crate::renderer::context::GpuContext,
        frame: &FrameSources<'_>,
        surface_manager: &crate::surface::SurfaceManager,
        sinks: HeadlessDeliverySinks,
        led: &LedFrame<'_>,
    ) {
        let (mixer, bus_feeds, domemaster_view) =
            (frame.mixer, frame.bus_feeds, frame.domemaster_view);
        let no_zones = crate::renderer::edge_blend::SurfaceOverlapZones::default();
        for output in outputs.iter_mut() {
            // An NDI sender carries its output's audio bus while it runs,
            // and falls silent when it is stopped.
            if let crate::renderer::context::UnifiedOutput::Headless(h) = &*output {
                if let crate::renderer::context::OutputTarget::NdiSend { sender_name } = &h.target {
                    let bus = h.audio_bus.as_deref().filter(|_| h.active);
                    sinks
                        .ndi_manager
                        .keep_audio(sender_name, bus, sinks.audio_mix);
                }
            }
            let h = match output {
                crate::renderer::context::UnifiedOutput::Headless(h) if h.active => h,
                _ => continue,
            };

            let mut encoder =
                context
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("Headless Output Encoder"),
                    });

            // Post-process edge blend only for Manual mode; Auto uses per-surface shader blend.
            let use_edge_blend = h.edge_blend_mode
                == crate::renderer::edge_blend::EdgeBlendMode::Manual
                && h.edge_blend.any_enabled();
            // When edge blending: render to intermediate, then blend → final texture.
            let render_target = if use_edge_blend {
                &h.edge_blend_texture_view
            } else {
                &h.texture_view
            };

            if let Some(layout) = &h.led {
                let draws = Self::led_draws(
                    layout,
                    frame,
                    led,
                    (h.width, h.height),
                    crate::renderer::context::HeadlessOutput::shows_no_transparency(
                        &h.target,
                        &h.resolved_presentation,
                    ),
                );
                let descs: Vec<crate::renderer::blit::PolygonDrawDesc<'_>> =
                    draws.iter().map(|d| d.desc(&no_zones)).collect();
                let (prepared, vertex_pool) =
                    h.polygon_pipeline
                        .prepare(&context.device, &context.queue, &descs);
                let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("Headless LED Pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: render_target,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                h.polygon_pipeline.draw(&mut rp, &prepared, &vertex_pool);
            } else if h.surface_assignments.is_empty() {
                // Fallback: simple blit from source — or the test card in
                // its place (`calibration_mode`).
                let card = led.output_cards.view(&h.uuid).filter(|_| {
                    h.calibration_mode == crate::renderer::context::CalibrationMode::Projector
                });
                let Some(source_view) = card
                    .or_else(|| Self::resolve_source(mixer, &h.source, domemaster_view, bus_feeds))
                else {
                    continue;
                };
                // A bus sends only its region of the master, as it does on a
                // screen; every other source is sent whole.
                let region = if card.is_none() {
                    Self::plain_region(&h.source, bus_feeds)
                } else {
                    ([1.0, 1.0], [0.0, 0.0])
                };
                // A Blackmagic output's frame is its format's: the picture
                // fitted into it, never stretched — its test card, made at
                // its pixels, filling it.
                let fitted = if card.is_some() {
                    None
                } else {
                    Self::plain_fit(h, led.master, region.0)
                };
                // Of another size than its picture — a recording or a stream
                // at half the show's, a Blackmagic format — the output
                // filters the picture's copy as code values, as a screen
                // does (see `as_coded_where_scaled`), on the terms of
                // `plain_draw` — and never its test card, made at its pixels.
                let (source_view, as_shown) = match Self::plain_draw(h, led.blends_edges, fitted) {
                    Some((rect, pixels)) if card.is_none() => Self::as_coded_where_scaled(
                        frame,
                        &h.source,
                        source_view,
                        region,
                        rect,
                        pixels,
                    ),
                    _ => (source_view, false),
                };
                h.blit_pipeline.set_presentation_of_region(
                    &context.queue,
                    h.rotation.index(),
                    &h.resolved_presentation,
                    region,
                    as_shown,
                );
                let bind_group = h
                    .blit_pipeline
                    .create_bind_group(&context.device, source_view);
                {
                    let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("Headless Blit Pass"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: render_target,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                store: wgpu::StoreOp::Store,
                            },
                            depth_slice: None,
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    if let Some([x, y, w, high]) = fitted {
                        let (width, height) = (h.width as f32, h.height as f32);
                        rp.set_viewport(x * width, y * height, w * width, high * height, 0.0, 1.0);
                    }
                    h.blit_pipeline.render(&mut rp, &bind_group);
                }
            } else {
                // Surface-routed rendering: render assigned surfaces with warp
                // Triangulate on the CPU, then prepare draws from the pipeline's
                // persistent param/vertex pools (no per-frame GPU buffer alloc).
                // Draw in global stacking order (surface-manager Vec order, index 0
                // = bottom), not per-assignment order — see 8i.12.
                let draws: Vec<crate::renderer::blit::PolygonDrawDesc<'_>> = surface_manager
                    .surfaces
                    .iter()
                    .filter_map(|surface| {
                        let assignment = h
                            .surface_assignments
                            .iter()
                            .find(|a| a.enabled && a.surface_uuid == surface.uuid)?;
                        let bb = surface.bounding_box();
                        let content_view = Self::resolve_source(
                            mixer,
                            &surface.source,
                            domemaster_view,
                            bus_feeds,
                        )?;
                        let (uv_scale, uv_offset) = Self::surface_uv(
                            &surface.source,
                            surface.content_mapping,
                            &bb,
                            bus_feeds,
                        );
                        // (A plain rectangle that draws its picture at
                        // another size than it is filters the picture's copy
                        // as code values — on an output that shows no
                        // transparency: see `led_draws`.)
                        let (content_view, coded) = if !led.blends_edges
                            && crate::renderer::context::HeadlessOutput::shows_no_transparency(
                                &h.target,
                                &h.resolved_presentation,
                            )
                            && Self::drawn_as_a_rectangle(surface)
                        {
                            Self::as_coded_where_scaled(
                                frame,
                                &surface.source,
                                content_view,
                                (uv_scale, uv_offset),
                                [bb.x, bb.y, bb.width, bb.height],
                                (h.width, h.height),
                            )
                        } else {
                            (content_view, false)
                        };
                        // Warp is per-surface now; `None` = no warp (native
                        // position). `effective_warp` applies auto-warp binding.
                        let eff_warp = surface.effective_warp();
                        // Combined (multi-contour) surface: a single warp mesh
                        // can't represent disjoint contours, so render every
                        // contour as a bounding-box UV fill (matches the editor).
                        let (homography, vertices) = if surface.extra_contours.is_empty() {
                            match eff_warp.as_ref() {
                                Some(crate::renderer::warp::WarpMode::CornerPin { corners }) => {
                                    let src_corners = [
                                        [bb.x, bb.y],
                                        [bb.x + bb.width, bb.y],
                                        [bb.x + bb.width, bb.y + bb.height],
                                        [bb.x, bb.y + bb.height],
                                    ];
                                    let homography =
                                        crate::renderer::warp::compute_forward_homography(
                                            &src_corners,
                                            corners,
                                        );
                                    let verts =
                                    crate::renderer::blit::PolygonBlitPipeline::triangulate_verts(
                                        &surface.vertices,
                                        bb.x,
                                        bb.y,
                                        bb.width,
                                        bb.height,
                                    );
                                    (Some(homography), verts)
                                }
                                Some(crate::renderer::warp::WarpMode::Mesh(mesh)) => (
                                    None,
                                    crate::renderer::blit::PolygonBlitPipeline::mesh_verts(mesh),
                                ),
                                // Bezier: tessellate the control cage into a mesh,
                                // then bake to verts (identity homography).
                                Some(crate::renderer::warp::WarpMode::Bezier(b)) => (
                                    None,
                                    crate::renderer::blit::PolygonBlitPipeline::mesh_verts(
                                        &b.tessellate(),
                                    ),
                                ),
                                None => (
                                    None,
                                    crate::renderer::blit::PolygonBlitPipeline::triangulate_verts(
                                        &surface.vertices,
                                        bb.x,
                                        bb.y,
                                        bb.width,
                                        bb.height,
                                    ),
                                ),
                            }
                        } else {
                            (
                                None,
                                crate::renderer::blit::PolygonBlitPipeline::triangulate_multi(
                                    &surface.vertices,
                                    &surface.extra_contours,
                                    bb.x,
                                    bb.y,
                                    bb.width,
                                    bb.height,
                                ),
                            )
                        };
                        Some(crate::renderer::blit::PolygonDrawDesc {
                            content_view,
                            uv_scale,
                            uv_offset,
                            homography,
                            overlap_zones: &assignment.overlap_zones,
                            coded,
                            vertices,
                            mask_uuid: &surface.uuid,
                            mask_uv_contours: surface.hole_uv_contours(),
                        })
                    })
                    .collect();

                let (prepared, vertex_pool) =
                    h.polygon_pipeline
                        .prepare(&context.device, &context.queue, &draws);

                {
                    let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("Headless Surface Pass"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: render_target,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                store: wgpu::StoreOp::Store,
                            },
                            depth_slice: None,
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    h.polygon_pipeline.draw(&mut rp, &prepared, &vertex_pool);
                }
            }

            // Apply edge blend post-process if any edge is enabled
            if use_edge_blend {
                h.edge_blend_pipeline.render(
                    &context.device,
                    &context.queue,
                    &mut encoder,
                    &h.edge_blend_texture_view,
                    &h.texture_view,
                    &h.edge_blend,
                );
            }

            // Syphon (macOS) publishes GPU-side (zero-copy): skip the CPU
            // readback entirely and hand the rendered texture to the server.
            #[cfg(target_os = "macos")]
            let is_syphon = matches!(
                &h.target,
                crate::renderer::context::OutputTarget::SyphonServer { .. }
            );
            #[cfg(not(target_os = "macos"))]
            let is_syphon = false;

            let is_ndi_p216 = matches!(
                (&h.target, &h.resolved_presentation.pixel_format),
                (
                    crate::renderer::context::OutputTarget::NdiSend { .. },
                    crate::renderer::context::PresentationPixelFormat::P216
                )
            );
            // A recording or the stream: its encoder takes NV12 made here.
            let is_nv12 = h.nv12.is_some()
                && h.subprocess
                    .as_ref()
                    .is_some_and(|subprocess| subprocess.takes_nv12());
            if is_nv12 {
                if let Some(converter) = h.nv12.as_mut() {
                    converter.encode(
                        &context.device,
                        &context.queue,
                        &mut encoder,
                        &h.texture,
                        sinks.drawn,
                    );
                }
            } else if is_ndi_p216 {
                if let crate::renderer::context::OutputTarget::NdiSend { sender_name } = &h.target {
                    if let Err(error) = sinks.ndi_manager.begin_p216_frame(
                        sender_name,
                        crate::ndi::P216FrameConversion {
                            device: &context.device,
                            queue: &context.queue,
                            encoder: &mut encoder,
                            source: &h.texture_view,
                            width: h.width,
                            height: h.height,
                            dither: h.presentation_request.dither,
                        },
                    ) {
                        stop_headless_output(
                            &h.name,
                            &mut h.active,
                            sinks.notifications,
                            format!("NDI P216 conversion failed: {error}"),
                        );
                    }
                }
            } else if !is_syphon {
                // Enqueue readback copy from the now-rendered texture
                h.readback
                    .begin_readback(&mut encoder, &h.texture, sinks.drawn);
            }
            context.submit(std::iter::once(encoder.finish()));

            if is_ndi_p216 {
                if let crate::renderer::context::OutputTarget::NdiSend { sender_name } = &h.target {
                    if let Err(error) = sinks.ndi_manager.try_send_p216(
                        sender_name,
                        &context.device,
                        h.width,
                        h.height,
                        sinks.encoder_fps,
                    ) {
                        stop_headless_output(
                            &h.name,
                            &mut h.active,
                            sinks.notifications,
                            format!("NDI P216 submission failed: {error}"),
                        );
                    }
                }
            }

            #[cfg(target_os = "macos")]
            if let crate::renderer::context::OutputTarget::SyphonServer { ref server_name } =
                h.target
            {
                sinks.syphon_manager.publish_frame_gpu(
                    context,
                    server_name,
                    &h.texture_view,
                    h.width,
                    h.height,
                );
            }

            if is_nv12 {
                let frames = h
                    .nv12
                    .as_mut()
                    .map(|converter| converter.try_read(&context.device))
                    .unwrap_or_default();
                for (made, frame) in frames {
                    if h.subprocess
                        .as_mut()
                        .is_some_and(|subprocess| !subprocess.feed_nv12(&frame, made))
                    {
                        // The recording or stream starts its encoder again
                        // itself, reading why it stopped from the subprocess.
                        h.active = false;
                        break;
                    }
                }
                continue;
            }

            // Deliver previous frame's readback data to target
            if !is_syphon && !is_ndi_p216 {
                let mut finished = h.readback.try_read_all(&context.device);
                let newest = finished.pop();
                // An encoder takes every frame read back, in the order drawn:
                // the earlier ones first, the newest as every target does.
                if let Some(subprocess) = h.subprocess.as_mut() {
                    for frame in &finished {
                        if !subprocess.feed_readback_frame(frame) {
                            break;
                        }
                    }
                }
                if let Some(frame_data) = newest {
                    let delivery = if h.subprocess.is_some() {
                        if h.subprocess
                            .as_mut()
                            .is_some_and(|subprocess| !subprocess.feed_readback_frame(&frame_data))
                        {
                            if matches!(
                                h.target,
                                crate::renderer::context::OutputTarget::Stream
                                    | crate::renderer::context::OutputTarget::Record
                            ) {
                                // The stream starts its own encoder again
                                // (`poll_stream`), and reads why it stopped
                                // from the subprocess, so it is left in place.
                                h.active = false;
                                continue;
                            }
                            if let Some(mut subprocess) = h.subprocess.take() {
                                subprocess.stop();
                            }
                            if matches!(
                                h.target,
                                crate::renderer::context::OutputTarget::SrtStream { .. }
                            ) {
                                crate::renderer::context::DeliveryResult::SrtNeedsRestart
                            } else {
                                crate::renderer::context::DeliveryResult::Failed(format!(
                                    "FFmpeg frame contract failed for '{}'",
                                    h.name
                                ))
                            }
                        } else {
                            crate::renderer::context::DeliveryResult::Ok
                        }
                    } else {
                        h.deliver_frame(frame_data, sinks.ndi_manager, sinks.encoder_fps)
                    };
                    match delivery {
                        crate::renderer::context::DeliveryResult::Failed(msg) => {
                            stop_headless_output(&h.name, &mut h.active, sinks.notifications, msg);
                            // A Blackmagic device is let go as its sender drops.
                            h.decklink = None;
                        }
                        crate::renderer::context::DeliveryResult::SrtNeedsRestart => {
                            // The disconnected client's PCM tap is now stale; drop it,
                            // then respawn the listener with a fresh audio tap so the
                            // reconnecting client gets audio again (parity with start).
                            if let Some(stale) = h.audio_pcm.take() {
                                stale.release(sinks.audio_manager);
                            }
                            let (url, codec) = match &h.target {
                                crate::renderer::context::OutputTarget::SrtStream {
                                    url,
                                    codec,
                                    ..
                                } => (url.clone(), codec.clone()),
                                _ => continue,
                            };
                            let device = h.target.audio_device().map(str::to_string);
                            let name = h.name.clone();
                            let (audio_input, passthrough) = super::state::resolve_output_audio(
                                sinks.audio_manager,
                                sinks.audio_mix,
                                sinks.notifications,
                                super::state::OutputAudio {
                                    bus: h.audio_bus.as_deref(),
                                    device: device.as_deref(),
                                },
                                &name,
                            );
                            match crate::renderer::FfmpegSubprocess::spawn_srt(
                                &url,
                                &codec,
                                h.presentation_request,
                                h.width,
                                h.height,
                                sinks.encoder_fps,
                                audio_input,
                            ) {
                                Ok(new_sub) => {
                                    h.subprocess = Some(Box::new(new_sub));
                                    h.audio_pcm = passthrough.map(Box::new);
                                    log::info!("SRT restarted for '{name}'");
                                }
                                Err(e) => {
                                    if let Some(pass) = passthrough {
                                        pass.release(sinks.audio_manager);
                                    }
                                    stop_headless_output(
                                        &name,
                                        &mut h.active,
                                        sinks.notifications,
                                        format!("Failed to restart SRT listener: {e}"),
                                    );
                                }
                            }
                        }
                        crate::renderer::context::DeliveryResult::Ok => {}
                    }
                }
            }
        }
    }

    /// Load files as decks one after another on a single background thread,
    /// sending each deck as soon as it is ready.
    ///
    /// For files dropped in together, where order is the point — twenty
    /// speaker slides must land in the channel in the order they were
    /// dropped. [`Self::spawn_deck_loads`] runs a thread per file, so its
    /// decks arrive in whatever order they finish.
    pub fn spawn_ordered_deck_loads(
        sender: &std::sync::mpsc::Sender<DeckLoadResult>,
        context: &crate::renderer::context::GpuContext,
        pending: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
        (render_width, render_height): (u32, u32),
        files: Vec<(DeckLoadToken, DeckFile)>,
    ) {
        use crate::deck::Deck;
        use std::sync::atomic::Ordering;

        if files.is_empty() {
            return;
        }
        let tx = sender.clone();
        let ctx = context.clone();
        let counter = pending.clone();
        counter.fetch_add(files.len(), Ordering::Relaxed);
        std::thread::spawn(move || {
            for (token, file) in files {
                let loaded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let file_name = |path: &std::path::Path| {
                        path.file_name()
                            .and_then(|f| f.to_str())
                            .unwrap_or("file")
                            .to_string()
                    };
                    match file {
                        DeckFile::Image(path) => (
                            file_name(&path),
                            Deck::new_from_image(&ctx, &path, render_width, render_height),
                        ),
                        DeckFile::Video(path) => (
                            file_name(&path),
                            Deck::new_from_video(&ctx, &path, render_width, render_height),
                        ),
                        DeckFile::Shader(shader) => {
                            let shader = *shader;
                            let name = shader.name();
                            let deck = if shader.metadata.is_compute() {
                                Deck::new_from_compute_shader(
                                    &ctx,
                                    shader,
                                    render_width,
                                    render_height,
                                )
                            } else {
                                Deck::new(&ctx, shader, render_width, render_height)
                            };
                            (name, deck)
                        }
                    }
                }));
                let (name, deck) = loaded.unwrap_or_else(|_| {
                    (
                        "file".to_string(),
                        Err(anyhow::anyhow!("panic loading a dropped file")),
                    )
                });
                let _ = tx.send(DeckLoadResult { token, deck, name });
                counter.fetch_sub(1, Ordering::Relaxed);
            }
        });
    }

    /// Open a native file picker on a background thread.
    /// Uses rfd's synchronous `FileDialog` which correctly dispatches to the
    /// main thread on macOS (`NSOpenPanel` requires main-thread presentation
    /// for proper focus/activation). Results are sent via channel.
    pub fn open_file_dialog(
        sender: &std::sync::mpsc::Sender<FileDialogResult>,
        kind: FileDialogKind,
        channel_uuid: Option<String>,
    ) {
        let tx = sender.clone();
        std::thread::spawn(move || {
            let dialog = match kind {
                FileDialogKind::Image => rfd::FileDialog::new().add_filter(
                    "Images",
                    &[
                        "png", "jpg", "jpeg", "bmp", "tiff", "tga", "webp", "svg", "svgz",
                    ],
                ),
                FileDialogKind::Video => rfd::FileDialog::new().add_filter(
                    "Video and sound",
                    &[
                        "mov", "mp4", "m4v", "avi", "mkv", "webm", "gif", "mp3", "wav", "m4a",
                        "aac", "flac", "ogg", "aif", "aiff",
                    ],
                ),
            };
            if let Some(paths) = dialog.pick_files() {
                if !paths.is_empty() {
                    let _ = tx.send(FileDialogResult {
                        kind,
                        channel_uuid,
                        paths,
                    });
                }
            }
        });
    }
}

/// While a present trace is made: the command buffers that ran on the GPU —
/// wgpu's own left out but for its uploads (`PendingWrites`), which ride on
/// whichever thread's submit comes next (see `renderer::present_trace`).
fn trace_gpu_runs(runs: &[crate::renderer::gpu_time::Ran]) {
    use crate::renderer::present_trace::{Step, TRACE};
    if !TRACE.recording() {
        return;
    }
    for run in runs {
        let internal = run.label.starts_with("(wgpu internal)");
        if !run.label.is_empty() && (!internal || run.label.contains("PendingWrites")) {
            let step = Step::Gpu {
                label: run.label.clone(),
                start: run.start,
                end: run.end,
            };
            TRACE.note_at(run.start, "", 0, step);
        }
    }
}

impl super::VardaApp {
    /// Each camera whose LUT its decks name in the show's LUT folder: the
    /// camera, and its profile named in full in `from` and in `to` — the
    /// folder a Save As copied it to — as the next frame will set it (see
    /// `CameraManager::set_profiles`). A camera whose LUT is named by a
    /// path of its own does not move.
    pub(crate) fn camera_lut_moves(
        &self,
        from: &std::path::Path,
        to: &std::path::Path,
    ) -> Vec<(
        crate::camera::CameraId,
        crate::engine::value::camera::CameraProfile,
        crate::engine::value::camera::CameraProfile,
    )> {
        lut_moves(
            self.mixer
                .channels()
                .iter()
                .flat_map(|channel| &channel.decks)
                .filter_map(|slot| Some((slot.deck.camera_id()?, &slot.deck.camera_profile))),
            from,
            to,
        )
    }
}

/// For each camera in `profiles` — its decks' in the order a frame reads
/// them, the last one's standing, as there — its profile named in full in
/// `from` and in `to`, where the two differ: a LUT named in the show's
/// folder.
fn lut_moves<'a>(
    profiles: impl Iterator<
        Item = (
            crate::camera::CameraId,
            &'a crate::engine::value::camera::CameraProfile,
        ),
    >,
    from: &std::path::Path,
    to: &std::path::Path,
) -> Vec<(
    crate::camera::CameraId,
    crate::engine::value::camera::CameraProfile,
    crate::engine::value::camera::CameraProfile,
)> {
    let mut standing = std::collections::BTreeMap::new();
    for (camera, profile) in profiles {
        standing.insert(camera, profile);
    }
    standing
        .into_iter()
        .map(|(camera, profile)| (camera, lut_in_full(profile, from), lut_in_full(profile, to)))
        .filter(|(_, before, after)| before != after)
        .collect()
}

/// `profile` with a LUT file named in full: a name is one in the show's LUT
/// folder, `luts`; a path is taken as it is.
fn lut_in_full(
    profile: &crate::engine::value::camera::CameraProfile,
    luts: &std::path::Path,
) -> crate::engine::value::camera::CameraProfile {
    use crate::engine::value::camera::CameraProfile;
    match profile {
        CameraProfile::Lut { file } if !std::path::Path::new(file).is_absolute() => {
            CameraProfile::Lut {
                file: luts.join(file).to_string_lossy().into_owned(),
            }
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::surface::{BoundingBox, ContentMapping};

    /// A ten-bit stream as an input, on Main: its picture is made from its
    /// planes at its bits (see `stream::Deep`) and drawn through the show
    /// like any other input's — the bars' colours on Main, no GPU error,
    /// the input not taken out of the show (its texture is of another kind
    /// than an eight-bit stream's: whatever draws it must take both).
    #[test]
    fn a_ten_bit_stream_input_is_drawn_on_main_from_its_planes() {
        use crate::engine::{CommandResult, EngineCommand, InputSource};
        use crate::mixer::{MainSource, MixMode};
        let Ok(gpu) = crate::renderer::context::GpuContext::new_headless() else {
            return;
        };
        if !crate::renderer::yuv_planes::YuvPlanes::supported(&gpu.device) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let playlist = dir.path().join("ten.m3u8");
        let made = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
            .args(["-i", "smptebars=size=640x360:rate=25", "-t", "6"])
            .args(["-c:v", "libx265", "-pix_fmt", "yuv420p10le", "-crf", "10", "-tag:v", "hvc1"])
            .args(["-g", "25", "-colorspace", "bt709", "-color_range", "tv"])
            .args(["-f", "hls", "-hls_time", "1", "-hls_list_size", "0"])
            .arg(&playlist)
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            return;
        }
        let Ok(mut app) = VardaApp::new(gpu, &crate::testing::headless_config()) else {
            return;
        };
        let CommandResult::OkWithId { uuid: input } = app.execute_command(EngineCommand::AddInput {
            source: InputSource::Hls {
                url: playlist.to_string_lossy().into_owned(),
            },
            name: None,
            audio: None,
        }) else {
            panic!("a stream input");
        };
        for cmd in [
            EngineCommand::SetMixMode {
                mode: MixMode::Program,
            },
            EngineCommand::TakeToMain {
                source: MainSource::Channel(input),
                fade: false,
            },
        ] {
            assert!(matches!(app.execute_command(cmd), CommandResult::Ok));
        }
        let frame = |app: &mut VardaApp| {
            app.advance_frame_state();
            app.render_mixer_frame();
            app.update_notifications();
        };
        let began = std::time::Instant::now();
        let mut shown = 0;
        while shown < 10 && began.elapsed() < std::time::Duration::from_secs(12) {
            frame(&mut app);
            if app.external_io.stream_manager.bits(0).is_some() {
                shown += 1;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert_eq!(app.external_io.stream_manager.bits(0), Some(10), "ten bits kept");
        assert_eq!(app.context.errors.fault_count(), 0, "no GPU error");

        // Main, in the middle of the bars' yellow (the second of seven).
        let main = app.mixer.composite_texture();
        assert_eq!(main.format(), wgpu::TextureFormat::Rgba16Float);
        let at = wgpu::Origin3d {
            x: main.width() * 3 / 14,
            y: main.height() * 3 / 10,
            z: 0,
        };
        let buffer = app.context.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("a pixel of Main"),
            size: 256,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = app
            .context
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: main,
                mip_level: 0,
                origin: at,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(256),
                    rows_per_image: Some(1),
                },
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        app.context.submit([encoder.finish()]);
        let slice = buffer.slice(..8);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        let _ = app.context.device.poll(wgpu::PollType::wait_indefinitely());
        let bytes = slice.get_mapped_range().expect("mapped");
        let half = |i: usize| half::f16::from_le_bytes([bytes[i * 2], bytes[i * 2 + 1]]).to_f32();
        let yellow = [half(0), half(1), half(2)];
        // 75 % bars: yellow is 0.75, 0.75, 0 as coded — 0.52 in light.
        assert!(
            (yellow[0] - 0.52).abs() < 0.05 && (yellow[1] - 0.52).abs() < 0.05 && yellow[2] < 0.03,
            "the bars' yellow on Main: {yellow:?}"
        );
    }

    /// An LED screen's draw says whether its picture is code values in both
    /// its forms: a window's, and an output's without one.
    #[test]
    fn an_led_screens_draw_carries_whether_its_picture_is_code_values() {
        let Ok(gpu) = crate::renderer::GpuContext::new_headless() else {
            eprintln!("Skipping: no headless GPU available");
            return;
        };
        let texture = gpu.create_compositing_texture(4, 4);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let no_zones = crate::renderer::edge_blend::SurfaceOverlapZones::default();
        for coded in [true, false] {
            let draw = LedDraw {
                quad: [[0.0, 0.0], [0.5, 0.0], [0.5, 0.5], [0.0, 0.5]],
                rect: [0.0, 0.0, 0.5, 0.5],
                uv_scale: [1.0, 1.0],
                uv_offset: [0.0, 0.0],
                view: &view,
                coded,
                uuid: "screen",
            };
            assert_eq!(draw.info().coded, coded, "in a window");
            assert_eq!(draw.desc(&no_zones).coded, coded, "without one");
        }
    }

    /// An output turned a quarter is asked about along its picture's own
    /// width and height: its size and the part drawn on, both the other way
    /// round; turned a half, or not at all, as they are.
    #[test]
    fn a_quarter_turn_swaps_the_outputs_size_and_the_part_drawn_on() {
        use crate::renderer::context::OutputRotation;
        let (rect, pixels) = ([0.1, 0.0, 0.8, 1.0], (1920, 1080));
        for turn in [OutputRotation::Deg90, OutputRotation::Deg270] {
            assert_eq!(
                VardaApp::as_turned(rect, pixels, turn),
                ([0.0, 0.1, 1.0, 0.8], (1080, 1920)),
                "{turn:?}"
            );
        }
        for turn in [OutputRotation::Deg0, OutputRotation::Deg180] {
            assert_eq!(VardaApp::as_turned(rect, pixels, turn), (rect, pixels), "{turn:?}");
        }
    }

    /// What is drawn scaled: anything but each pixel of the part on one
    /// pixel of the output.
    #[test]
    fn a_part_drawn_scaled_is_one_not_on_its_own_pixels() {
        let whole = ([1.0, 1.0], [0.0, 0.0]);
        let all = [0.0, 0.0, 1.0, 1.0];
        let scaled = VardaApp::draws_scaled;
        assert!(!scaled(whole, (3840, 2160), all, (3840, 2160)), "all of it, at its size");
        assert!(scaled(whole, (3840, 2160), all, (1920, 1080)), "all of it, halved");
        assert!(scaled(whole, (1920, 1080), all, (3840, 2160)), "all of it, doubled");
        // A part 2560×896 from (640, 0) onto 2560×896 at (640, 0) of a feed
        // the picture's size: its own pixels.
        let part = ([2560.0 / 3840.0, 896.0 / 2160.0], [640.0 / 3840.0, 0.0]);
        let at = [640.0 / 3840.0, 0.0, 2560.0 / 3840.0, 896.0 / 2160.0];
        assert!(!scaled(part, (3840, 2160), at, (3840, 2160)), "a part at its own pixels");
        // The same feed shown on a window half its size: not.
        assert!(scaled(part, (3840, 2160), at, (1920, 1080)), "that part on a smaller window");
        // The whole picture fitted into that part: not.
        assert!(scaled(whole, (3840, 2160), at, (3840, 2160)), "all of it fitted into a part");
        // Half a pixel off, at its own size: between its pixels.
        let off = [640.5 / 3840.0, 0.0, 2560.0 / 3840.0, 896.0 / 2160.0];
        assert!(scaled(part, (3840, 2160), off, (3840, 2160)), "half a pixel off");
        // Begun half a pixel in and put half a pixel in: on its pixels.
        let begun_between = ([2560.0 / 3840.0, 896.0 / 2160.0], [640.5 / 3840.0, 0.0]);
        assert!(!scaled(begun_between, (3840, 2160), off, (3840, 2160)), "half a pixel in, both");
        // Wider than high by one pixel in 3840: not its size.
        let wider = [0.0, 0.0, 1.0, 1.0];
        assert!(scaled(whole, (3839, 2160), wider, (3840, 2160)), "a pixel wider");
        assert!(scaled(whole, (3840, 2159), wider, (3840, 2160)), "a pixel higher");
        // Taken from half a pixel into the picture, at its own size.
        let from_between = ([2560.0 / 3840.0, 896.0 / 2160.0], [640.5 / 3840.0, 0.0]);
        assert!(scaled(from_between, (3840, 2160), at, (3840, 2160)), "from between two pixels");
        let down_between = ([2560.0 / 3840.0, 896.0 / 2160.0], [640.0 / 3840.0, 0.5 / 2160.0]);
        assert!(scaled(down_between, (3840, 2160), at, (3840, 2160)), "and down");
        let lower = [640.0 / 3840.0, 0.5 / 2160.0, 2560.0 / 3840.0, 896.0 / 2160.0];
        assert!(scaled(part, (3840, 2160), lower, (3840, 2160)), "half a pixel lower");
        // Mirrored, at its own pixels: its own size still.
        let mirrored = ([-2560.0 / 3840.0, 896.0 / 2160.0], [3200.0 / 3840.0, 0.0]);
        assert!(!scaled(mirrored, (3840, 2160), at, (3840, 2160)), "mirrored at its own pixels");
        // Mirrored, the picture runs the other way under the output's
        // pixels: begun a quarter of a pixel in and put a quarter short, it
        // is on its pixels (the two add up to a whole) — as one not
        // mirrored would be between them; put a quarter in as well, it is
        // half a pixel off, where one not mirrored would be on them.
        let mirrored_between = ([-2560.0 / 3840.0, 896.0 / 2160.0], [3200.25 / 3840.0, 0.0]);
        let a_quarter_short = [639.75 / 3840.0, 0.0, 2560.0 / 3840.0, 896.0 / 2160.0];
        let a_quarter_in = [640.25 / 3840.0, 0.0, 2560.0 / 3840.0, 896.0 / 2160.0];
        assert!(
            !scaled(mirrored_between, (3840, 2160), a_quarter_short, (3840, 2160)),
            "mirrored: a quarter in, a quarter short"
        );
        assert!(
            scaled(mirrored_between, (3840, 2160), a_quarter_in, (3840, 2160)),
            "mirrored: a quarter in, both"
        );
    }

    /// What is drawn as a plain rectangle: four corners in their order, no
    /// further outline, no warp but the one that follows the shape.
    #[test]
    fn a_plain_rectangle_is_four_corners_in_order_unwarped() {
        let rect = || {
            crate::surface::Surface::new_rect("r".into(), 0.25, 0.25, 0.5, 0.5, OutputSource::Master)
        };
        let plain = VardaApp::drawn_as_a_rectangle;
        assert!(plain(&rect()), "a rectangle as it is made");
        let mut turned = rect();
        turned.vertices.rotate_left(1);
        assert!(!plain(&turned), "its corners begun at another");
        let mut sheared = rect();
        sheared.vertices[1][1] += 0.1;
        assert!(!plain(&sheared), "a corner moved");
        // (A fifth corner on its left side, and a second outline inside it:
        // neither changes the box its four corners are held against.)
        let mut five = rect();
        five.vertices.push([0.25, 0.5]);
        assert!(!plain(&five), "five corners");
        let mut two = rect();
        two.extra_contours.push(vec![[0.4, 0.4], [0.6, 0.4], [0.6, 0.6]]);
        assert!(!plain(&two), "a second outline");
        let mut warped = rect();
        warped.warp = Some(warped.conforming_warp());
        warped.warp_bound = false;
        assert!(!plain(&warped), "a warp of the operator's own");
        let mut bound = rect();
        bound.warp = Some(bound.conforming_warp());
        assert!(plain(&bound), "a warp kept, but the shape's followed");
    }

    /// A bus sent to a screen from its card keeps its own shape there: whole,
    /// as large as fits, black around it. (It was drawn over the whole
    /// screen — a 3840×1024 bus stretched over a 16:9 monitor.) A bus of the
    /// screen's own shape is drawn as it was, and so is every surface that
    /// is not a bus's own screen.
    #[test]
    fn a_buss_own_screen_keeps_the_buss_shape() {
        use crate::app::{BusFeed, FeedPicture};
        use crate::renderer::context::SurfaceAssignment;
        use crate::renderer::edge_blend::{
            EdgeBlendConfig, EdgeBlendMode, OverlapZone, SurfaceOverlapZones,
        };
        let whole = vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
        let mut stage = crate::surface::SurfaceManager::new();
        let made = |stage: &mut crate::surface::SurfaceManager, vertices: &[[f32; 2]], source| {
            let uuid = stage.add_polygon_surface("a screen".into(), vertices.to_vec(), source);
            stage
                .surfaces
                .iter()
                .find(|s| s.uuid == uuid)
                .expect("made")
                .clone()
        };
        let bus = |uuid: &str| OutputSource::BusProgram(uuid.to_string());
        let feed = |share: [f32; 2]| BusFeed {
            picture: FeedPicture::Source(OutputSource::Master),
            uv_scale: share,
            uv_offset: [0.0, 0.0],
        };
        // A 3840×2160 show: PGM all of it, LED its 3840×1024.
        let show = 3840.0 / 2160.0;
        let feeds = std::collections::HashMap::from([
            ("pgm".to_string(), feed([1.0, 1.0])),
            ("led".to_string(), feed([1.0, 1024.0 / 2160.0])),
        ]);
        let fitted = |surface: &crate::surface::Surface, pixels| {
            VardaApp::bus_screen_fitted(surface, &feeds, show, pixels)
        };
        let near = |a: f32, b: f32| (a - b).abs() < 1e-4;

        // The LED bus on a 1920×1080 monitor: as wide as it, 512 high, in
        // the middle — and the same surface still (its warp follows it).
        let led = made(&mut stage, &whole, bus("led"));
        let drawn = fitted(&led, (1920, 1080)).expect("fitted");
        let bb = drawn.bounding_box();
        assert!(near(bb.x, 0.0) && near(bb.width, 1.0), "{bb:?}");
        assert!(near(bb.height, 512.0 / 1080.0), "{bb:?}");
        assert!(near(bb.y, (1.0 - 512.0 / 1080.0) / 2.0), "{bb:?}");
        assert_eq!(drawn.uuid, led.uuid);
        assert_eq!(drawn.source, led.source);
        assert!(drawn.effective_warp().is_some(), "its warp, from its new shape");

        // PGM on a monitor of the show's shape: as it was. On a 16:10 one:
        // bars above and below. Turned on its side (the output's pixels as
        // it is turned): bars too.
        let pgm = made(&mut stage, &whole, bus("pgm"));
        assert!(fitted(&pgm, (1920, 1080)).is_none(), "the screen's own shape");
        assert!(fitted(&pgm, (3840, 2160)).is_none());
        let bb = fitted(&pgm, (1920, 1200)).expect("fitted").bounding_box();
        assert!(near(bb.width, 1.0) && near(bb.height, 1080.0 / 1200.0), "{bb:?}");
        let bb = fitted(&pgm, (1080, 1920)).expect("fitted").bounding_box();
        assert!(near(bb.width, 1.0) && near(bb.height, 1080.0 * 1080.0 / 1920.0 / 1920.0));
        // A bus that is gone: the show's shape.
        let gone = made(&mut stage, &whole, bus("gone"));
        assert!(fitted(&gone, (1920, 1080)).is_none());
        assert!(fitted(&gone, (1920, 1200)).is_some());

        // Not a bus's own screen: drawn as it is.
        let master = made(&mut stage, &whole, OutputSource::Master);
        assert!(fitted(&master, (1920, 1200)).is_none(), "follows no bus");
        let part = [[0.0, 0.0], [0.5, 0.0], [0.5, 1.0], [0.0, 1.0]];
        let shaped = made(&mut stage, &part, bus("led"));
        assert!(fitted(&shaped, (1920, 1080)).is_none(), "shaped by the operator");
        let mut warped = led.clone();
        warped.warp_bound = false;
        warped.warp = Some(led.conforming_warp());
        assert!(fitted(&warped, (1920, 1080)).is_none(), "warped by the operator");
        let mut joined = led.clone();
        joined.extra_contours = vec![part.to_vec()];
        assert!(fitted(&joined, (1920, 1080)).is_none(), "joined with another");
        // A show that blends the edges of its outputs anywhere — an
        // output on Auto, a ramp set by hand, a zone of an overlap — has
        // its surfaces drawn as they are on every output.
        let assigned = |zones: Vec<OverlapZone>| SurfaceAssignment {
            surface_uuid: led.uuid.clone(),
            overlap_zones: SurfaceOverlapZones { zones },
            enabled: true,
        };
        let plain_edges = EdgeBlendConfig::default();
        let mut ramped = EdgeBlendConfig::default();
        ramped.left.enabled = true;
        let zone = OverlapZone {
            uv_rect: [0.0, 0.0, 0.2, 1.0],
            gamma: 2.0,
            ramp_x: -1.0,
            ramp_y: 0.0,
        };
        let plain = [assigned(Vec::new())];
        let zoned = [assigned(Vec::new()), assigned(vec![zone])];
        let blends = |outputs: &[(EdgeBlendMode, &EdgeBlendConfig, &[SurfaceAssignment])]| {
            VardaApp::blends_edges(outputs.iter().copied())
        };
        let manual = EdgeBlendMode::Manual;
        assert!(!blends(&[]), "no output");
        assert!(!blends(&[(manual, &plain_edges, &plain), (manual, &plain_edges, &[])]));
        assert!(
            blends(&[(manual, &plain_edges, &plain), (EdgeBlendMode::Auto, &plain_edges, &[])]),
            "an output on Auto"
        );
        assert!(
            blends(&[(manual, &plain_edges, &plain), (manual, &ramped, &plain)]),
            "a ramp set by hand"
        );
        assert!(blends(&[(manual, &plain_edges, &zoned)]), "a zone of an overlap");

        // An output draws its surfaces as they are while it calibrates, in
        // a show that blends, and unless it is given one surface alone.
        let other = SurfaceAssignment {
            surface_uuid: pgm.uuid.clone(),
            overlap_zones: SurfaceOverlapZones::default(),
            enabled: true,
        };
        let off = SurfaceAssignment {
            enabled: false,
            ..other.clone()
        };
        assert!(!VardaApp::draws_as_they_are(false, false, &plain), "a bus's own window");
        assert!(VardaApp::draws_as_they_are(true, false, &plain), "calibrating");
        assert!(VardaApp::draws_as_they_are(false, true, &plain), "a show that blends");
        assert!(VardaApp::draws_as_they_are(false, false, &[]), "given none: shows all");
        assert!(
            VardaApp::draws_as_they_are(false, false, &[plain[0].clone(), other]),
            "a stage of two"
        );
        assert!(
            !VardaApp::draws_as_they_are(false, false, &[plain[0].clone(), off]),
            "the other switched off: its own window still"
        );

        // An output's surfaces, each as it draws it: the LED bus's screen
        // fitted, PGM's and the master's as they are — and all as they are
        // where that is asked.
        let all = [led.clone(), pgm.clone(), master.clone()];
        let screens = |as_they_are| {
            VardaApp::bus_screens_fitted(&all, as_they_are, &feeds, show, (1920, 1080))
                .iter()
                .map(Option::is_some)
                .collect::<Vec<bool>>()
        };
        assert_eq!(screens(false), [true, false, false]);
        assert_eq!(screens(true), [false, false, false], "as they are");

        let mut holed = led.clone();
        holed.hole_contours = vec![vec![[0.4, 0.4], [0.6, 0.4], [0.6, 0.6]]];
        assert!(fitted(&holed, (1920, 1080)).is_none(), "with a hole cut in it");
        // (One whose warp was taken off altogether is still plain.)
        let mut flat = led.clone();
        flat.warp_bound = false;
        flat.warp = None;
        assert!(fitted(&flat, (1920, 1080)).is_some(), "no warp at all");
    }

    /// Only a camera whose LUT its decks name in the show's folder moves
    /// with it — named by the last of its decks, as a frame sets it; one
    /// named by a path of its own, even the same file, does not, nor one
    /// with no LUT.
    #[test]
    fn only_luts_named_in_the_show_move_with_it() {
        use crate::engine::value::camera::CameraProfile;
        let lut = |file: &str| CameraProfile::Lut { file: file.into() };
        let named = lut("look.cube");
        let by_path = lut("/shows/A/.varda/luts/look.cube");
        let built_in = CameraProfile::SonySLog3;
        let moves = lut_moves(
            [
                (1, &named),
                (2, &by_path),
                (3, &built_in),
                (4, &by_path),
                (4, &named),
                (5, &named),
                (5, &by_path),
            ]
            .into_iter(),
            std::path::Path::new("/shows/A/.varda/luts"),
            std::path::Path::new("/shows/B/.varda/luts"),
        );
        let in_b = lut("/shows/B/.varda/luts/look.cube");
        assert_eq!(
            moves,
            vec![(1, by_path.clone(), in_b.clone()), (4, by_path, in_b)]
        );
    }

    /// A camera's LUT named by file is the one in the show's LUT folder; one
    /// chosen by path stays where it is; a built-in profile is untouched.
    #[test]
    fn a_camera_lut_named_by_file_is_found_in_the_shows_lut_folder() {
        use crate::engine::value::camera::CameraProfile;
        let luts = std::path::Path::new("/Shows/conference/.varda/luts");
        let named = CameraProfile::Lut {
            file: "Film to Video.cube".into(),
        };
        assert_eq!(
            lut_in_full(&named, luts),
            CameraProfile::Lut {
                file: "/Shows/conference/.varda/luts/Film to Video.cube".into()
            }
        );
        let chosen = CameraProfile::Lut {
            file: "/Volumes/LUTs/s709.cube".into(),
        };
        assert_eq!(lut_in_full(&chosen, luts), chosen);
        assert_eq!(
            lut_in_full(&CameraProfile::SonyHlg, luts),
            CameraProfile::SonyHlg
        );
    }

    #[test]
    fn compute_uv_fill() {
        let bb = BoundingBox {
            x: 0.2,
            y: 0.3,
            width: 0.4,
            height: 0.5,
        };
        let (scale, offset) = VardaApp::compute_uv(ContentMapping::Fill, &bb);
        assert_eq!(scale, [1.0, 1.0]);
        assert_eq!(offset, [0.0, 0.0]);
    }

    #[test]
    fn compute_uv_mapped() {
        let bb = BoundingBox {
            x: 0.2,
            y: 0.3,
            width: 0.4,
            height: 0.5,
        };
        let (scale, offset) = VardaApp::compute_uv(ContentMapping::Mapped, &bb);
        assert_eq!(scale, [0.4, 0.5]);
        assert_eq!(offset, [0.2, 0.3]);
    }

    #[test]
    fn compute_uv_mapped_full_canvas() {
        let bb = BoundingBox {
            x: 0.0,
            y: 0.0,
            width: 1.0,
            height: 1.0,
        };
        let (scale, offset) = VardaApp::compute_uv(ContentMapping::Mapped, &bb);
        // Full canvas mapped should behave like fill
        assert_eq!(scale, [1.0, 1.0]);
        assert_eq!(offset, [0.0, 0.0]);
    }

    #[test]
    fn fps_smoothing_converges() {
        let gpu = crate::renderer::context::GpuContext::new_headless();
        let Ok(gpu) = gpu else {
            eprintln!("Skipping: no headless GPU available");
            return;
        };
        let config = crate::testing::headless_config();
        let Ok(mut app) = VardaApp::new(gpu, &config) else {
            eprintln!("Skipping: VardaApp creation failed");
            return;
        };
        // Seed with 60 identical FPS values
        app.frame_stats.fps_history.clear();
        for _ in 0..60 {
            app.frame_stats.fps_history.push_back(60.0);
        }
        app.frame_stats.fps_smoothed = VardaApp::frames_a_second(&app.frame_stats.fps_history);
        assert!((app.frame_stats.fps_smoothed - 60.0).abs() < 0.01);
    }

    /// The rate shown is the frames over the time they took, however
    /// unevenly they came: a frame 25 ms after the one before and the next
    /// 8⅓ ms after it, over and over, are sixty a second — not the 80 their
    /// own rates average to. And it is never above the rate of the frames
    /// that came fastest, nor under that of the slowest.
    #[test]
    fn the_rate_shown_is_frames_over_their_time_however_unevenly_they_come() {
        let rates = |times: &[f32]| -> std::collections::VecDeque<f32> {
            times.iter().cycle().take(60).map(|ms| 1000.0 / ms).collect()
        };
        let even = VardaApp::frames_a_second(&rates(&[1000.0 / 60.0]));
        assert!((even - 60.0).abs() < 0.01, "even frames: {even}");
        let uneven = VardaApp::frames_a_second(&rates(&[25.0, 25.0 / 3.0]));
        assert!((uneven - 60.0).abs() < 0.01, "uneven frames: {uneven}");
        let slow = VardaApp::frames_a_second(&rates(&[1000.0 / 41.0]));
        assert!((slow - 41.0).abs() < 0.01, "a steady 41: {slow}");
        let one_late = VardaApp::frames_a_second(&rates(&[
            16.667, 16.667, 16.667, 16.667, 50.0, 16.667, 16.667, 16.667, 16.667, 16.667,
        ]));
        // (Ten frames in 200 ms: fifty a second. Their own rates average 56.)
        assert!((one_late - 50.0).abs() < 0.05, "one frame in ten three frames long: {one_late}");
        assert!(VardaApp::frames_a_second(&std::collections::VecDeque::new()).abs() < f32::EPSILON, "none");
    }

    /// As frames come, the rate shown is that of the last sixty; a pause
    /// between two of them is not a frame, and does not hold the rate down;
    /// every time between frames is kept for the pacing figures, the last
    /// three hundred.
    #[test]
    fn the_rate_shown_follows_the_frames_as_they_come() {
        let Ok(gpu) = crate::renderer::context::GpuContext::new_headless() else {
            eprintln!("Skipping: no headless GPU available");
            return;
        };
        let Ok(mut app) = VardaApp::new(gpu, &crate::testing::headless_config()) else {
            eprintln!("Skipping: VardaApp creation failed");
            return;
        };
        app.frame_stats.fps_history.clear();
        app.frame_stats.intervals.clear();
        // A late frame and its catch-up, forty times over: sixty a second.
        for _ in 0..40 {
            app.note_frame_time(0.025);
            app.note_frame_time(0.025 / 3.0);
        }
        assert!((app.frame_stats.fps_smoothed - 60.0).abs() < 0.05, "{}", app.frame_stats.fps_smoothed);
        assert_eq!(app.frame_stats.fps_history.len(), 60, "the last sixty");
        assert_eq!(app.frame_stats.intervals.len(), 80, "every one's time kept");
        // A dialog, two seconds: kept among the times, not in the rate.
        app.note_frame_time(2.0);
        assert!((app.frame_stats.fps_smoothed - 60.0).abs() < 0.05, "after a pause: {}", app.frame_stats.fps_smoothed);
        assert_eq!(app.frame_stats.intervals.len(), 81);
        assert!((app.frame_stats.intervals[80] - 2000.0).abs() < 0.01);
        // Then a steady thirty: the rate comes down to it within sixty frames.
        for _ in 0..60 {
            app.note_frame_time(1.0 / 30.0);
        }
        assert!((app.frame_stats.fps_smoothed - 30.0).abs() < 0.05, "{}", app.frame_stats.fps_smoothed);
        for _ in 0..400 {
            app.note_frame_time(1.0 / 30.0);
        }
        assert_eq!(app.frame_stats.intervals.len(), crate::app::PACING_FRAMES, "the last three hundred");
    }

    /// The app tells the mixer of each frame that started late — the time
    /// since the frame before, as the late frames shown are counted — and
    /// the tile drawn before it gives way: an off-air input whose every
    /// tile draw is followed by a frame thirty milliseconds on is drawn
    /// four times in four seconds, not forty, and the state says its tile
    /// rests.
    #[test]
    fn a_frame_that_started_late_is_laid_to_the_tile_drawn_before_it() {
        let Ok(gpu) = crate::renderer::context::GpuContext::new_headless() else {
            eprintln!("Skipping: no headless GPU available");
            return;
        };
        let Ok(mut app) = VardaApp::new(gpu, &crate::testing::headless_config()) else {
            eprintln!("Skipping: VardaApp creation failed");
            return;
        };
        for (channel, colour) in [(0, [0.0, 0.0, 1.0, 1.0]), (1, [1.0, 0.0, 0.0, 1.0])] {
            let deck = crate::deck::Deck::new_solid_color(&app.context, colour, 64, 64).expect("a deck");
            app.mixer.channel_mut(channel).expect("a channel").add_deck(deck);
        }
        app.mixer.set_mix_mode(crate::mixer::MixMode::Program);
        let on_main = app.mixer.channel(0).unwrap().uuid().to_string();
        app.mixer
            .main_mut()
            .take(crate::mixer::MainSource::Channel(on_main), false);
        app.set_ui_tiles(true);
        app.set_tile_channels(vec![1]);
        let drawn = |app: &VardaApp| app.mixer.channel(1).unwrap().frames_drawn();
        let seconds = |app: &mut VardaApp, n: u32, late_ms: f32| {
            let before = drawn(app);
            let mut drew = false;
            for _ in 0..n * 60 {
                app.note_frame_time(if drew { late_ms / 1000.0 } else { 1.0 / 60.0 });
                let was = drawn(app);
                app.render_mixer_frame();
                drew = drawn(app) > was;
            }
            drawn(app) - before
        };
        // Twenty milliseconds after a tile's draw is not late: at its rate.
        assert_eq!(seconds(&mut app, 2, 20.0), 20, "a frame 20 ms on is on time");
        assert!(app.build_engine_state().pacing.tiles_resting.is_empty());
        // Thirty is: two draws, then one after a second, one after two more.
        assert_eq!(seconds(&mut app, 4, 30.0), 4, "a frame 30 ms on is late");
        assert_eq!(app.build_engine_state().pacing.tiles_resting, vec![1], "the state says so");
        // And of how many frames are in flight: it is the frame a late one
        // waited for that it is laid to.
        assert_eq!(app.mixer.frames_in_flight, 1);
        app.set_frames_in_flight(3);
        app.note_frame_time(1.0 / 60.0);
        app.render_mixer_frame();
        assert_eq!(app.mixer.frames_in_flight, 3, "told of the frames in flight");
    }

    #[test]
    fn fps_smoothing_window_cap() {
        let gpu = crate::renderer::context::GpuContext::new_headless();
        let Ok(gpu) = gpu else {
            eprintln!("Skipping: no headless GPU available");
            return;
        };
        let config = crate::testing::headless_config();
        let Ok(mut app) = VardaApp::new(gpu, &config) else {
            eprintln!("Skipping: VardaApp creation failed");
            return;
        };
        // Push more than 60 entries
        app.frame_stats.fps_history.clear();
        for _ in 0..100 {
            app.frame_stats.fps_history.push_back(30.0);
            if app.frame_stats.fps_history.len() > 60 {
                app.frame_stats.fps_history.pop_front();
            }
        }
        assert_eq!(
            app.frame_stats.fps_history.len(),
            60,
            "Window should cap at 60 entries"
        );
    }

    // ── Offensive: catch_unwind pattern delivers error through channel ──

    #[test]
    fn catch_unwind_delivers_error_on_panic() {
        let (tx, rx) = std::sync::mpsc::channel::<DeckLoadResult>();
        let counter = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let c = counter.clone();
        c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                || -> (String, anyhow::Result<crate::deck::Deck>) {
                    panic!("simulated loader panic");
                },
            ));
            let (name, deck) = match result {
                Ok((name, deck)) => (name, deck),
                Err(_) => (
                    "panicked".to_string(),
                    Err(anyhow::anyhow!("panic in loader")),
                ),
            };
            let _ = tx.send(DeckLoadResult {
                token: DeckLoadToken(0),
                deck,
                name,
            });
            c.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        });

        let msg = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("should receive result even after panic");
        assert!(msg.deck.is_err(), "deck should be an error after panic");
        assert_eq!(msg.name, "panicked");
        // Counter should be back to zero (cleanup ran)
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "counter must decrement even after panic"
        );
    }

    #[test]
    fn stopping_a_headless_output_toasts_the_operator() {
        let mut notifications = crate::notifications::NotificationSystem::new();
        let mut active = true;
        super::stop_headless_output(
            "Show rec",
            &mut active,
            &mut notifications,
            "Subprocess write failed for 'Show rec'",
        );
        assert!(!active);
        let visible = notifications.visible();
        assert_eq!(visible.len(), 1);
        assert_eq!(
            visible[0].level,
            crate::notifications::NotificationLevel::Error
        );
        assert!(visible[0].message.contains("Show rec"));
        assert!(visible[0].message.contains("stopped"));
    }
}
