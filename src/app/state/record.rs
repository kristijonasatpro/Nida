//! Recording in the engine: its settings, saved with the stage, and while it
//! runs a headless output of its own — kept apart from the outputs list —
//! that renders the source at the recording's size and feeds the encoder.
//! See [`crate::record`].

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::engine::{CommandResult, ErrorCode};
use crate::record::{RecordOptions, RecordSettings, RecordStatus};
use crate::renderer::context::{HeadlessOutput, OutputTarget, UnifiedOutput};

use super::{encoder_fps, resolve_output_audio, OutputAudio};

/// Wait before continuing in a new file after the encoder stopped by itself.
const ENCODER_RETRY: Duration = Duration::from_secs(1);
/// The stretch over which dropped encoder frames are counted.
const BEHIND_WINDOW: Duration = Duration::from_secs(10);
/// Time for a new encoder to spin up before its dropped frames count.
const SETTLE: Duration = Duration::from_secs(3);

/// Recording's state in the engine.
#[derive(Default)]
pub(crate) struct Recording {
    pub(crate) settings: RecordSettings,
    /// The recording's own output while it runs, as a one-element list the
    /// headless render pass takes like any output.
    pub(crate) output: Vec<UnifiedOutput>,
    started_at: Option<Instant>,
    /// The number of the take running, or of the last one: one more at
    /// every start.
    pub(crate) take: u64,
    /// The take's time stamp, shared by every file of it.
    stamp: String,
    /// Files of this take, in order.
    files: Vec<PathBuf>,
    last_file: Option<PathBuf>,
    retry_at: Option<Instant>,
    problem: Option<String>,
    dropped_seen: u64,
    /// The time this file's dropped frames covered as of the last check, and
    /// each recent rise in it.
    dropped_secs_seen: f64,
    drops: std::collections::VecDeque<(Instant, f64)>,
    /// Frames dropped by earlier files of this take.
    dropped_before: u64,
    /// The rate the current file's encoder was started at: frames reach it
    /// at that rate whatever the target is changed to since.
    fps: u32,
    /// The current file's size and the free space, looked up away from the
    /// engine while the take runs.
    disk: Option<crate::record::DiskWatch>,
    /// The encoder for the next file being started on a thread of its own
    /// — the file chosen there too (see `EncoderStart`).
    starting: Option<super::outputs::EncoderStart<(crate::renderer::FfmpegSubprocess, PathBuf)>>,
    /// Every file handed to an encoder this run: none is handed twice — one
    /// stopped before it started may yet make its file.
    given: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<PathBuf>>>,
}

impl super::super::VardaApp {
    pub fn record_settings(&self) -> &RecordSettings {
        &self.recording.settings
    }

    /// Put saved settings in place, as a workspace loads. A recording that
    /// is running is stopped first.
    pub(crate) fn load_record_settings(&mut self, settings: Option<RecordSettings>) {
        if self.record_running() {
            log::info!("Stop recording: a show is being loaded");
            self.cmd_stop_recording();
        }
        let mut settings = settings.unwrap_or_default();
        settings.options = settings.options.normalized();
        self.recording.settings = settings;
    }

    pub fn record_running(&self) -> bool {
        !self.recording.output.is_empty()
    }

    /// How the recording is doing.
    /// Whether the recording's frames reach its encoder as NV12 made on the
    /// GPU (for tests: nothing on screen says).
    #[doc(hidden)]
    pub fn record_encoder_takes_nv12(&self) -> bool {
        matches!(
            self.recording.output.first(),
            Some(UnifiedOutput::Headless(h))
                if h.nv12.is_some()
                    && h.subprocess.as_ref().is_some_and(|s| s.takes_nv12())
        )
    }

    pub fn record_status(&self) -> RecordStatus {
        let last_file = self
            .recording
            .last_file
            .as_ref()
            .map(|p| p.display().to_string());
        if !self.record_running() {
            return RecordStatus::idle(last_file);
        }
        let current = self.recording.files.last();
        let (bytes, free_bytes) = self
            .recording
            .disk
            .as_ref()
            .map_or((0, None), |disk| (disk.bytes(), disk.free()));
        let fps = if self.recording.fps > 0 {
            self.recording.fps
        } else {
            encoder_fps(self.target_fps)
        };
        // Frames dropped covering more than a hundredth of the last stretch,
        // as measured when they were dropped, at whatever rate the show runs.
        let recent: f64 = self
            .recording
            .drops
            .iter()
            .filter(|(at, _)| at.elapsed() <= BEHIND_WINDOW)
            .map(|(_, secs)| secs)
            .sum();
        let behind = recent > BEHIND_WINDOW.as_secs_f64() / 100.0;
        let starting = self.recording.starting.is_some();
        let problem = self.recording.problem.clone().or_else(|| {
            if starting {
                // Not recording yet: its encoder still starting.
                Some("Starting the recording…".into())
            } else if free_bytes.is_some_and(|b| b < crate::record::LOW_SPACE_BYTES) {
                Some("The disk is nearly full".into())
            } else if behind {
                Some("The encoder cannot keep up — frames are left out or repeated".into())
            } else {
                None
            }
        });
        RecordStatus {
            recording: true,
            take: self.recording.take,
            secs: self
                .recording
                .started_at
                .map_or(0.0, |at| at.elapsed().as_secs_f32()),
            file: current.map(|p| p.display().to_string()),
            files: self
                .recording
                .files
                .iter()
                .map(|p| p.display().to_string())
                .collect(),
            bytes,
            free_bytes,
            problem,
            dropped: self.recording.dropped_before + self.recording.dropped_seen,
            fps,
            file_fps: self.recording.settings.options.fps.unwrap_or(fps).max(1),
            last_file,
            starting,
            audio_bus: match self.recording.output.first() {
                Some(UnifiedOutput::Headless(h)) => h.audio_bus.clone(),
                _ => None,
            },
        }
    }

    /// Change what is recorded and how. While recording only the source can
    /// change; the rest waits for a stop.
    pub fn cmd_set_record_options(&mut self, options: RecordOptions) -> CommandResult {
        let options = options.normalized();
        if self.record_running() {
            // What is recorded, and the reminder to record, can change
            // while recording; the file's own settings cannot.
            let current = &self.recording.settings.options;
            let only_source = RecordOptions {
                source: current.source.clone(),
                warn_when_off: current.warn_when_off,
                ..options.clone()
            } == *current;
            if !only_source {
                return CommandResult::Err {
                    code: ErrorCode::InvalidInput,
                    message: "Stop recording to change its settings".into(),
                };
            }
            if let Some(UnifiedOutput::Headless(h)) = self.recording.output.first_mut() {
                h.source = options.source.clone();
            }
        }
        self.recording.settings.options = options;
        CommandResult::Ok
    }

    /// Start recording into a new file named by the date and time.
    pub fn cmd_start_recording(&mut self) -> CommandResult {
        if self.record_running() {
            return CommandResult::Ok;
        }
        let options = self.recording.settings.options.clone();
        let size = options
            .size
            .unwrap_or((self.render_width, self.render_height));
        let mut output = HeadlessOutput::new(
            &self.context.device,
            "Record".into(),
            options.source.clone(),
            OutputTarget::Record,
            size.0,
            size.1,
        );
        output.audio_bus = options
            .audio_bus
            .clone()
            .filter(|bus| self.audio_mix.bus_name(bus).is_some())
            .or_else(|| self.audio_mix.default_bus().map(str::to_string));
        self.recording.output = vec![UnifiedOutput::Headless(output)];
        self.recording.take += 1;
        self.recording.stamp = crate::record::timestamp_now();
        self.recording.files.clear();
        self.recording.problem = None;
        self.recording.retry_at = None;
        self.recording.dropped_before = 0;
        self.recording.disk = Some(crate::record::DiskWatch::start(options.folder.clone()));
        if let Err(message) = self.spawn_record_encoder(false) {
            self.release_record_output();
            return CommandResult::Err {
                code: ErrorCode::InternalError,
                message,
            };
        }
        self.recording.started_at = Some(Instant::now());
        CommandResult::Ok
    }

    /// Start recording for a command over the bus: `reply` answered once
    /// its encoder runs — or failed — rather than as it is asked for.
    pub(crate) fn start_recording_for_command(&mut self, reply: Option<crate::app::Reply>) {
        let result = self.cmd_start_recording();
        match (&result, self.recording.starting.as_mut()) {
            (CommandResult::Ok, Some(start)) => start.replies.extend(reply),
            _ => {
                if let Some(reply) = reply {
                    let _ = reply.send(result);
                }
            }
        }
    }

    /// Answer whoever waits for the recording to start: Nida is quitting.
    pub(crate) fn refuse_record_start(&mut self) {
        if let Some(start) = self.recording.starting.as_mut() {
            start.answer(&CommandResult::Err {
                code: ErrorCode::Unavailable,
                message: "Nida is quitting".into(),
            });
        }
    }

    /// Stop recording, asked for from outside Nida's window (the API, a
    /// controller) or by a show being loaded. The file is finished on a
    /// background thread.
    pub fn cmd_stop_recording(&mut self) -> CommandResult {
        self.stop_recording(false)
    }

    /// Stop recording. `in_the_window`: the operator's own stop, clicked in
    /// the Record window — any other is said on the screen as it happens.
    pub(crate) fn stop_recording(&mut self, in_the_window: bool) -> CommandResult {
        if self.record_running() {
            self.release_record_output();
            // A take stopped before its first file opened keeps the last.
            if let Some(file) = self.recording.files.last() {
                self.recording.last_file = Some(file.clone());
            }
            log::info!("Recording stopped");
            // A stop the operator did not make himself — a program's over
            // the API, a controller's, a show being loaded — is said on the
            // screen at the moment it happens, as a warning while streaming
            // is on: otherwise it is found when the take is looked for. His
            // own stop, clicked in the Record window, needs no telling.
            let before_a_file = self.recording.files.is_empty();
            if !in_the_window {
                if self.stream_is_on() {
                    self.session.notifications.warn(if before_a_file {
                        "Recording was stopped before it began, while streaming. \
                         Open REC and choose Start recording."
                    } else {
                        "Recording stopped while streaming. \
                         Open REC and choose Start recording for a new file."
                    });
                } else if before_a_file {
                    self.notify_info("Recording was stopped before it began.");
                } else {
                    self.notify_info("Recording stopped.");
                }
            }
        }
        self.recording.started_at = None;
        self.recording.problem = None;
        self.recording.retry_at = None;
        CommandResult::Ok
    }

    fn release_record_output(&mut self) {
        self.recording.disk = None;
        if let Some(mut start) = self.recording.starting.take() {
            start.answer(&CommandResult::Err {
                code: ErrorCode::Unavailable,
                message: "The recording was stopped before it started".into(),
            });
            if let Some(pass) = start.passthrough.take() {
                pass.release(&mut self.audio_manager);
            }
        }
        for output in self.recording.output.drain(..) {
            if let UnifiedOutput::Headless(mut h) = output {
                if let Some(mut sub) = h.subprocess.take() {
                    sub.stop();
                }
                if let Some(pass) = h.audio_pcm.take() {
                    pass.release(&mut self.audio_manager);
                }
            }
        }
    }

    /// Start the encoder on the take's next file, with a fresh audio tap —
    /// on a thread of its own, taken in once there (see
    /// [`Self::take_started_record`]). `again`: after the last one stopped.
    fn spawn_record_encoder(&mut self, again: bool) -> Result<(), String> {
        let Self {
            recording,
            audio_manager,
            audio_mix,
            session,
            target_fps,
            ..
        } = self;
        let Some(UnifiedOutput::Headless(h)) = recording.output.first_mut() else {
            return Err("Not recording".into());
        };
        if let Some(mut old) = h.subprocess.take() {
            recording.dropped_before += old.frames_dropped();
            old.stop();
        }
        h.active = false;
        if let Some(stale) = h.audio_pcm.take() {
            stale.release(audio_manager);
        }
        let options = recording.settings.options.clone();
        let (stamp, part, given) = (
            recording.stamp.clone(),
            recording.files.len() + 1,
            std::sync::Arc::clone(&recording.given),
        );
        let (audio_input, passthrough) = resolve_output_audio(
            audio_manager,
            audio_mix,
            &mut session.notifications,
            OutputAudio {
                bus: h.audio_bus.as_deref(),
                device: None,
            },
            "Record",
        );
        // Frames go to the encoder as NV12 made on the GPU where they can.
        let fps = encoder_fps(*target_fps);
        let size = (h.width, h.height);
        let nv12 = crate::renderer::nv12::nv12_fits(h.width, h.height);
        // The file chosen there as well: choosing it looks at the disk.
        let make = move || {
            let file = crate::record::file_path_unused(
                &options.folder,
                &stamp,
                part,
                options.format.extension(),
                &given,
            );
            crate::renderer::FfmpegSubprocess::spawn_record_with(
                &options,
                size,
                fps,
                audio_input,
                &file,
                nv12,
            )
            .map(|sub| (sub, file))
        };
        match super::outputs::EncoderStart::begin(
            "record-start".into(),
            make,
            passthrough,
            fps,
            again,
        ) {
            Ok(start) => {
                recording.starting = Some(start);
                Ok(())
            }
            Err((message, passthrough)) => {
                if let Some(pass) = passthrough {
                    pass.release(audio_manager);
                }
                Err(message)
            }
        }
    }

    /// The encoder being started for the next file, taken in once there —
    /// or, failing, said: the take stops if it was its first, else it is
    /// tried again in a while. Whether one is still starting (the rest of
    /// the frame's check then waits).
    pub(crate) fn take_started_record(&mut self) -> bool {
        let Some(start) = &self.recording.starting else {
            return false;
        };
        let Some(made) = start.made() else {
            return true;
        };
        let Some(mut start) = self.recording.starting.take() else {
            return false;
        };
        let Self {
            recording,
            audio_manager,
            context,
            ..
        } = self;
        match made {
            Ok((sub, path)) => {
                let Some(UnifiedOutput::Headless(h)) = recording.output.first_mut() else {
                    if let Some(pass) = start.passthrough.take() {
                        pass.release(audio_manager);
                    }
                    return false;
                };
                h.keep_nv12(&context.device, sub.takes_nv12());
                h.subprocess = Some(Box::new(sub));
                h.audio_pcm = start.passthrough.take().map(Box::new);
                h.active = true;
                h.started_at = Some(Instant::now());
                if let Some(disk) = &recording.disk {
                    disk.file(path.clone());
                }
                recording.files.push(path);
                recording.dropped_seen = 0;
                recording.dropped_secs_seen = 0.0;
                recording.drops.clear();
                recording.fps = start.fps;
                if start.again {
                    log::info!("Recording continues in a new file");
                }
                start.answer(&CommandResult::Ok);
            }
            Err(error) => {
                if let Some(pass) = start.passthrough.take() {
                    pass.release(audio_manager);
                }
                let message = error.to_string();
                start.answer(&CommandResult::Err {
                    code: ErrorCode::InternalError,
                    message: message.clone(),
                });
                if start.again {
                    self.recording.problem = Some(format!("Cannot record: {message}"));
                    self.recording.retry_at = Some(Instant::now() + ENCODER_RETRY * 3);
                } else {
                    log::warn!("Recording could not start: {message}");
                    self.notify_error(format!("Recording could not start: {message}"));
                    self.release_record_output();
                    self.recording.started_at = None;
                }
            }
        }
        false
    }

    /// Kill the recording's encoder as a crash would — for tests.
    #[doc(hidden)]
    pub fn kill_record_encoder_for_test(&mut self) {
        if let Some(UnifiedOutput::Headless(h)) = self.recording.output.first_mut() {
            if let Some(sub) = h.subprocess.as_mut() {
                sub.kill_process();
            }
        }
    }

    /// Once a frame: continue in a new file when the encoder stopped by
    /// itself, and watch whether it keeps up.
    pub(crate) fn poll_recording(&mut self) {
        if self.take_started_record() {
            return;
        }
        let Some(UnifiedOutput::Headless(h)) = self.recording.output.first_mut() else {
            return;
        };
        let running = h.active && h.subprocess.as_mut().is_some_and(|s| s.is_running());
        if running {
            let dropped = h.subprocess.as_ref().map_or(0, |s| s.frames_dropped());
            let secs = h.subprocess.as_ref().map_or(0.0, |s| s.dropped_secs());
            let settled = h.started_at.is_some_and(|at| at.elapsed() > SETTLE);
            let now = Instant::now();
            if secs > self.recording.dropped_secs_seen && settled {
                self.recording
                    .drops
                    .push_back((now, secs - self.recording.dropped_secs_seen));
            }
            while self
                .recording
                .drops
                .front()
                .is_some_and(|(at, _)| now.duration_since(*at) > BEHIND_WINDOW)
            {
                self.recording.drops.pop_front();
            }
            self.recording.dropped_seen = dropped;
            self.recording.dropped_secs_seen = secs;
            return;
        }
        let now = Instant::now();
        match self.recording.retry_at {
            None => {
                let why = h
                    .subprocess
                    .as_ref()
                    .and_then(|s| s.last_error())
                    .unwrap_or_else(|| "it stopped".into());
                log::warn!("Recording encoder stopped: {why}");
                self.recording.problem = Some(format!(
                    "The recording stopped ({why}) — continuing in a new file"
                ));
                h.active = false;
                self.recording.retry_at = Some(now + ENCODER_RETRY);
            }
            Some(at) if now >= at => match self.spawn_record_encoder(true) {
                Ok(()) => {
                    // Taken in once started (see `take_started_record`).
                    // The problem stays shown: the take is now in two files.
                    self.recording.retry_at = None;
                }
                Err(error) => {
                    self.recording.problem = Some(format!("Cannot record: {error}"));
                    self.recording.retry_at = Some(now + ENCODER_RETRY * 3);
                }
            },
            Some(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::VardaApp as App;

    fn headless_app() -> Option<App> {
        let gpu = crate::renderer::context::GpuContext::new_headless().ok()?;
        App::new(gpu, &crate::testing::headless_config()).ok()
    }

    /// A Stop confirmed in the window is for the take (the broadcast) it
    /// was confirmed on. The window's actions are done a moment after the
    /// status it was drawn from was read: when that take was stopped and
    /// another started in that moment — over the API — the window's Stop
    /// does not stop the new one, and says so; named for the one running,
    /// it stops it.
    #[test]
    fn a_window_stop_does_not_stop_the_take_that_replaced_its_own() {
        use crate::engine::EngineCommand;
        let Some(mut app) = headless_app() else {
            return;
        };
        let an_output = |app: &crate::app::VardaApp, target: OutputTarget| {
            UnifiedOutput::Headless(HeadlessOutput::new(
                &app.context.device,
                "Out".into(),
                crate::engine::value::render::OutputSource::Master,
                target,
                64,
                36,
            ))
        };
        let warned = |app: &crate::app::VardaApp, of: &str| {
            app.session.notifications.visible().iter().any(|n| {
                n.message.contains(of)
                    && n.message.contains("was not stopped")
                    && matches!(n.level, crate::notifications::NotificationLevel::Warning)
            })
        };
        let window_stop = |app: &mut crate::app::VardaApp,
                           cmd: EngineCommand,
                           take: Option<u64>,
                           broadcast: Option<u64>| {
            let mut actions = crate::usecases::ui::UIActions::new();
            actions.commands.push(cmd);
            actions.session.stop_recording_take = take;
            actions.session.stop_broadcast = broadcast;
            app.apply_engine_actions(&mut actions);
        };

        // Take 1 was confirmed on; take 2 runs by the time the Stop is done.
        app.recording.output = vec![an_output(&app, OutputTarget::Record)];
        app.recording.take = 2;
        window_stop(&mut app, EngineCommand::StopRecording, Some(1), None);
        assert!(app.record_running(), "the take that replaced it was stopped");
        assert!(warned(&app, "recording"), "and nothing said of it");
        assert_eq!(app.record_status().take, 2);
        // Named for the take that runs: stopped.
        window_stop(&mut app, EngineCommand::StopRecording, Some(2), None);
        assert!(!app.record_running());
        assert_eq!(app.record_status().take, 0, "no take, no number");

        // The stream, likewise.
        app.streaming.output = vec![an_output(&app, OutputTarget::Stream)];
        app.streaming.broadcast = 5;
        window_stop(&mut app, EngineCommand::StopStream, None, Some(4));
        assert!(app.stream_is_on(), "the broadcast that replaced it was stopped");
        assert!(warned(&app, "stream"));
        assert_eq!(app.stream_status().broadcast, 5);
        window_stop(&mut app, EngineCommand::StopStream, None, Some(5));
        assert!(!app.stream_is_on());

        // A Stop that names nothing (not the window's two clicks) stops
        // what runs, as before.
        app.recording.output = vec![an_output(&app, OutputTarget::Record)];
        window_stop(&mut app, EngineCommand::StopRecording, None, None);
        assert!(!app.record_running());
    }

    /// A recording stopped from outside Nida's window — over the API, by a
    /// controller, by a show being loaded — says so on the screen at that
    /// moment, as a warning while streaming is on. The operator's own stop,
    /// clicked in the Record window, says nothing: he knows. Stopping what
    /// is not recording says nothing either.
    #[test]
    fn a_recording_stopped_from_outside_the_window_says_so_on_the_screen() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let an_output = |app: &crate::app::VardaApp, target: OutputTarget| {
            UnifiedOutput::Headless(HeadlessOutput::new(
                &app.context.device,
                "Out".into(),
                crate::engine::value::render::OutputSource::Master,
                target,
                64,
                36,
            ))
        };
        let said = |app: &crate::app::VardaApp| -> Vec<(String, bool)> {
            app.session
                .notifications
                .visible()
                .iter()
                .filter(|n| n.message.contains("Recording stopped"))
                .map(|n| {
                    (
                        n.message.clone(),
                        matches!(n.level, crate::notifications::NotificationLevel::Warning),
                    )
                })
                .collect()
        };
        assert!(matches!(app.cmd_stop_recording(), CommandResult::Ok));
        assert!(said(&app).is_empty(), "nothing was recording: {:?}", said(&app));

        // The operator's own stop, while streaming too: not a word.
        app.recording.output = vec![an_output(&app, OutputTarget::Record)];
        app.streaming.output = vec![an_output(&app, OutputTarget::Stream)];
        app.recording.files = vec![PathBuf::from("/takes/a.mp4")];
        let own = app.execute_command_gui(crate::engine::EngineCommand::StopRecording);
        assert!(matches!(
            own,
            crate::engine::CommandOutcome::Plain(CommandResult::Ok)
        ));
        assert!(!app.record_running(), "it is stopped all the same");
        assert!(said(&app).is_empty(), "his own stop: {:?}", said(&app));
        app.streaming.output.clear();

        app.recording.output = vec![an_output(&app, OutputTarget::Record)];
        app.recording.files = vec![PathBuf::from("/takes/a.mp4")];
        assert!(matches!(app.cmd_stop_recording(), CommandResult::Ok));
        assert!(!app.record_running());
        assert_eq!(said(&app), [("Recording stopped.".to_string(), false)]);

        // While streaming is on: a warning, and saying so.
        app.recording.output = vec![an_output(&app, OutputTarget::Record)];
        app.streaming.output = vec![an_output(&app, OutputTarget::Stream)];
        assert!(matches!(app.cmd_stop_recording(), CommandResult::Ok));
        let now = said(&app);
        assert!(
            now.iter().any(|(text, warning)| *warning
                && text
                    == "Recording stopped while streaming. \
                        Open REC and choose Start recording for a new file."),
            "{now:?}"
        );
        // Stopped before its first file was there: said as that.
        app.recording.files.clear();
        app.recording.output = vec![an_output(&app, OutputTarget::Record)];
        assert!(matches!(app.cmd_stop_recording(), CommandResult::Ok));
        let now: Vec<String> = app
            .session
            .notifications
            .visible()
            .iter()
            .map(|n| n.message.clone())
            .collect();
        assert!(
            now.iter().any(|text| text.contains("stopped before it began, while streaming")),
            "{now:?}"
        );
        app.streaming.output.clear();
    }

    /// Each command that starts or stops what goes out has a name for the
    /// log, where it is written with who asked for it; no other has.
    #[test]
    fn what_starts_or_stops_the_recording_or_the_streams_is_named_for_the_log() {
        use crate::app::commands::out_switch;
        use crate::engine::EngineCommand as C;
        assert_eq!(out_switch(&C::StartRecording), Some("Start recording"));
        assert_eq!(out_switch(&C::StopRecording), Some("Stop recording"));
        assert_eq!(out_switch(&C::StartStream), Some("Start streaming"));
        assert_eq!(out_switch(&C::StopStream), Some("Stop streaming"));
        assert_eq!(out_switch(&C::RescanAudioDevices), None);
        assert_eq!(out_switch(&C::SaveWorkspace), None);
    }

    /// While recording, the reminder to record (and the picture) can be
    /// changed; the file's own settings cannot.
    #[test]
    fn the_reminder_changes_while_recording_the_files_settings_do_not() {
        let Some(mut app) = headless_app() else {
            return;
        };
        // Recording, as far as the settings go: an output in place, no
        // encoder started.
        let output = HeadlessOutput::new(
            &app.context.device,
            "Record".into(),
            crate::engine::value::render::OutputSource::Master,
            OutputTarget::Record,
            64,
            36,
        );
        let mut output = output;
        output.audio_bus = Some("busa0001".into());
        app.recording.output = vec![UnifiedOutput::Headless(output)];
        assert!(app.record_running());
        assert_eq!(
            app.record_status().audio_bus.as_deref(),
            Some("busa0001"),
            "the bus it started with, for its meter"
        );
        let current = app.recording.settings.options.clone();
        let reminded = RecordOptions {
            warn_when_off: !current.warn_when_off,
            ..current.clone()
        };
        assert!(matches!(
            app.cmd_set_record_options(reminded.clone()),
            CommandResult::Ok
        ));
        assert_eq!(app.recording.settings.options, reminded);
        let other_folder = RecordOptions {
            folder: PathBuf::from("/elsewhere"),
            ..reminded.clone()
        };
        assert!(matches!(
            app.cmd_set_record_options(other_folder),
            CommandResult::Err { .. }
        ));
        assert_eq!(app.recording.settings.options, reminded, "unchanged");
        app.recording.output.clear();
    }
}
