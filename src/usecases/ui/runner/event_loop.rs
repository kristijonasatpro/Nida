//! winit event-loop wiring: the `ApplicationHandler` callbacks and the
//! [`WindowHost`] abstraction over the parts of `ActiveEventLoop` the render
//! paths need.
//!
//! This is the only place that reacts to raw winit events. Everything it decides
//! is delegated straight back to `UIRunner`, so the per-frame logic stays
//! testable without an event loop — see `/spec/app-presentation-boundary.md`.

use super::UIRunner;
use crate::app::VardaApp;
use crate::renderer::context::GpuContext;
use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::ActiveEventLoop,
    window::{Window, WindowId},
};

/// The slice of the winit event loop that the per-frame render paths actually use.
///
/// `render_headless` and `render` are long functions, but they touch
/// `ActiveEventLoop` in only a handful of places: to exit, and to let `VardaApp`
/// reconcile output windows and monitors (which must happen on the event-loop
/// thread). Naming that dependency as a trait lets the render paths be driven
/// without a real event loop, which is otherwise impossible to construct in a
/// test. See `/spec/app-presentation-boundary.md` for why winit access is
/// confined to this boundary.
pub(crate) trait WindowHost {
    /// Ask the event loop to terminate.
    fn exit(&self);
    /// Create any output windows the engine has queued.
    fn create_pending_outputs(&self, varda: &mut VardaApp);
    /// Refresh the engine's cached monitor list.
    fn refresh_monitors(&self, varda: &mut VardaApp);
    /// Create any queued interactive (HTML) surfaces.
    #[cfg(feature = "html")]
    fn create_pending_interactive(&self, varda: &mut VardaApp);
}

impl WindowHost for ActiveEventLoop {
    fn exit(&self) {
        ActiveEventLoop::exit(self);
    }

    fn create_pending_outputs(&self, varda: &mut VardaApp) {
        varda.create_pending_outputs(self);
    }

    fn refresh_monitors(&self, varda: &mut VardaApp) {
        varda.refresh_monitors(self);
    }

    #[cfg(feature = "html")]
    fn create_pending_interactive(&self, varda: &mut VardaApp) {
        varda.create_pending_interactive(self);
    }
}

impl ApplicationHandler for UIRunner {
    /// The engine thread drew a frame (see `engine_thread`): the control
    /// window shows it at its next turn.
    fn user_event(&mut self, _event_loop: &ActiveEventLoop, (): ()) {
        self.ui_due = true;
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        // Guard re-entry (resumed can be called multiple times on some platforms)
        if self.varda.is_some() {
            return;
        }

        let startup_t0 = std::time::Instant::now();
        log::info!("[STARTUP] resumed() entered — beginning initialization");

        if self.config.headless {
            // Headless: no main window, no egui — GPU without window surface
            log::info!("[STARTUP] Headless mode: skipping main window creation");
            let gpu = match GpuContext::new_headless() {
                Ok(gpu) => gpu,
                Err(e) => {
                    log::error!("Failed to create headless GPU context: {e}");
                    event_loop.exit();
                    return;
                }
            };
            self.finish_init(gpu, None, startup_t0, event_loop);
            // Headless has no window, so no events ever arrive to wake the
            // loop. winit's default `ControlFlow` is `Wait`, which suspends
            // the thread until one does — so without this the loop runs only
            // while incidental startup events trickle in, then blocks forever
            // and stops draining commands. Pacing is handled by the sleep in
            // `about_to_wait`, so polling here costs no spin.
            event_loop.set_control_flow(winit::event_loop::ControlFlow::Poll);
        } else {
            // Windowed: create main UI window, then spawn GPU init on a background
            // thread so we return from resumed() immediately.  On macOS (especially
            // under Rosetta / Intel), blocking the main thread during Metal device
            // creation causes a GCD dispatch-queue deadlock because Metal needs to
            // dispatch work back to the main queue.  By returning to the event loop
            // we keep that queue alive; about_to_wait() polls the thread handle and
            // finishes initialization once the GPU is ready.
            let window_icon = {
                static ICON_BYTES: &[u8] = include_bytes!("../../../../assets/icon.png");
                image::load_from_memory(ICON_BYTES).ok().and_then(|img| {
                    let rgba = img.into_rgba8();
                    let (w, h) = (rgba.width(), rgba.height());
                    winit::window::Icon::from_rgba(rgba.into_raw(), w, h).ok()
                })
            };
            let mut window_attrs = control_window();
            if let Some(icon) = window_icon {
                window_attrs = window_attrs.with_window_icon(Some(icon));
            }

            let window_static: &'static Window = match event_loop.create_window(window_attrs) {
                Ok(w) => {
                    log::info!("[STARTUP] Window created ({:.0?})", startup_t0.elapsed());
                    Box::leak(Box::new(w))
                }
                Err(e) => {
                    log::error!("Failed to create window: {e}");
                    event_loop.exit();
                    return;
                }
            };
            self.main_window_id = Some(window_static.id());
            self.window = Some(window_static);

            // Kick a redraw so macOS marks the window as "live" — required for
            // Metal/CALayer to function correctly (see wgpu#5722).
            window_static.request_redraw();

            // Create wgpu instance + surface on the main thread (macOS requires
            // NSView/CAMetalLayer access from the main thread), then hand off
            // adapter/device creation to a background thread.
            log::info!("[STARTUP] Creating surface on main thread...");
            let (instance, surface, size) =
                match GpuContext::create_surface_for_window(window_static) {
                    Ok(triple) => triple,
                    Err(e) => {
                        log::error!("Failed to create surface: {e}");
                        event_loop.exit();
                        return;
                    }
                };

            log::info!("[STARTUP] Spawning GPU adapter/device init on background thread...");
            self.startup_t0 = Some(startup_t0);
            self.gpu_init_handle = Some(std::thread::spawn(move || {
                pollster::block_on(GpuContext::new_with_surface(instance, surface, size))
            }));

            // Return immediately — about_to_wait() will complete initialization.
            // Keep polling so the event loop stays responsive.
            event_loop.set_control_flow(winit::event_loop::ControlFlow::Poll);
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        // The control window taking or losing the keyboard, as it happens —
        // while Nida is still starting too: the clicker read with another
        // app in front stands aside while the window hears its keys (see
        // `crate::clicker`).
        if self.main_window_id == Some(window_id) {
            if let WindowEvent::Focused(focused) = &event {
                self.main_focused = *focused;
                crate::clicker::set_focused(*focused || self.panel_windows.any_focused());
            }
            // Minimised or covered — while starting too: its tiles are not
            // seen, so off-air inputs are not drawn for them.
            if let WindowEvent::Occluded(hidden) = &event {
                self.ui_occluded = *hidden;
            }
        }
        if self.varda.is_none() && self.engine.is_none() {
            return;
        }
        // An output covers the control window's screen: Esc in a window of
        // Nida's lying under it takes it off — the operator sees one picture
        // where the controls were, not which window hears the keys. (An
        // output's own window, and another output's: see
        // `take_output_off_screen_by_id`.) A click or another key at that
        // output puts the hint up again (see the output's window, below).
        let under_the_cover = self.over_controls.as_ref().is_some_and(|over| {
            esc_is_for_the_cover(
                self.main_window_id == Some(window_id),
                self.panel_windows.is_on(window_id, over.display),
            )
        });
        if under_the_cover && is_esc_press(&event) {
            // (By where the control window is now: a frame ago is what
            // `over_controls` knows.)
            let control = self.window.and_then(Window::current_monitor);
            let taken = self.with_engine("Esc at an output over the controls", |this| {
                this.varda.as_mut().and_then(|varda| {
                    varda.look_by_the_controls_now(control)?;
                    varda.take_off_output_over_controls(None)
                })
            });
            match taken {
                Some(Some(name)) => {
                    log::info!("Output '{name}' taken off the control window's screen (Esc)");
                    return;
                }
                // None covers it any more: the key is the window's own.
                Some(None) => {}
                None => {
                    log::warn!("Esc at an output over the controls went unhandled: the engine was busy");
                    return;
                }
            }
        }
        // A panel's window of its own: its egui input (the show's shortcuts
        // run in its pass, on its keys). Nida holding the keyboard in either
        // window, for the clicker.
        let is_input = !matches!(event, WindowEvent::RedrawRequested);
        if self
            .panel_windows
            .window_event(window_id, &event, self.gpu.as_ref())
        {
            if is_input {
                self.note_input();
            }
            if let WindowEvent::Focused(_) = &event {
                crate::clicker::set_focused(self.main_focused || self.panel_windows.any_focused());
            }
            return;
        }
        if self.main_window_id == Some(window_id) {
            if is_input {
                self.note_input();
            }
            // A key held since before the window had the keyboard repeats
            // into it: not its press (see `HeldKeys`).
            if !self.main_held.takes(&event) {
                return;
            }
            if let (Some(window), Some(egui_state)) = (self.window, &mut self.egui_state) {
                if egui_state.on_window_event(window, &event).consumed {
                    return;
                }
            }
            match event {
                WindowEvent::CloseRequested => {
                    log::info!("Close requested, saving workspace and exiting...");
                    self.quit(event_loop);
                }
                WindowEvent::Resized(new_size) => {
                    self.cached_screen_size = new_size;
                    self.apply_ui_render_scale();
                    self.resize_ui_surface(new_size);
                }
                WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                    self.cached_scale_factor = scale_factor as f32;
                    self.apply_ui_render_scale();
                }
                // Moved to another screen: drawn at that one's share.
                WindowEvent::Moved(_) => self.apply_ui_render_scale(),
                WindowEvent::RedrawRequested => {
                    self.render(event_loop);
                    // Frame pacing: don't request_redraw() here.
                    // about_to_wait() asks for the next once the engine
                    // thread has drawn one.
                }
                _ => {}
            }
        } else {
            // An output (or interactive HTML) window: the engine's, so it is
            // borrowed for events that change it — not for every pointer move.
            // A click or a key at the output over the controls puts its
            // hint up again; an Esc at any output's window is weighed. Both
            // by where the control window is at this moment, not a frame
            // ago (see `look_by_the_controls_now`).
            let at_the_cover = is_press(&event)
                && self.over_controls.as_ref().is_some_and(|over| over.window == window_id);
            let esc = is_esc_press(&event);
            let wanted = matches!(
                event,
                WindowEvent::CloseRequested
                    | WindowEvent::Resized(_)
                    | WindowEvent::Moved(_)
                    | WindowEvent::Occluded(_)
                    | WindowEvent::KeyboardInput { .. }
            ) || at_the_cover
                || cfg!(feature = "html");
            if wanted {
                let control = (esc || at_the_cover).then(|| self.window.and_then(Window::current_monitor));
                let handled = self.with_engine("an output window's event", |this| {
                    if let Some(varda) = this.varda.as_mut() {
                        if let Some(control) = control {
                            let over = varda.look_by_the_controls_now(control);
                            if let Some(over) = over.filter(|over| !esc && over.window == window_id) {
                                Self::hint_over_controls(&over);
                            }
                        }
                        output_window_event(varda, window_id, event);
                    }
                });
                if handled.is_none() {
                    log::warn!("An output window's event went unhandled: the engine was busy");
                }
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // The API's Shutdown or Ctrl-C: the windowed app saves and quits as
        // on ⌘Q (headless does so in `render_headless`) — Ctrl-C while the
        // GPU is still being set up included. Answered "ok", it went on
        // running.
        if !self.config.headless
            && self
                .shutdown_flag
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            log::info!("Shutdown requested: saving workspace and exiting...");
            self.quit(event_loop);
            return;
        }

        // ── Phase 2 of deferred GPU init: poll the background thread ────
        if let Some(handle) = self.gpu_init_handle.as_ref() {
            if handle.is_finished() {
                let handle = self.gpu_init_handle.take().unwrap();
                let startup_t0 = self.startup_t0.take().unwrap();
                match handle.join().expect("GPU init thread panicked") {
                    Ok((gpu, win_surface)) => {
                        log::info!("[STARTUP] GPU context ready ({:.0?})", startup_t0.elapsed());
                        self.finish_init(gpu, Some(win_surface), startup_t0, event_loop);
                    }
                    Err(e) => {
                        log::error!("Failed to create render context: {e}");
                        event_loop.exit();
                        return;
                    }
                }
            } else {
                // GPU init still in progress — keep the event loop alive.
                event_loop.set_control_flow(winit::event_loop::ControlFlow::Poll);
                return;
            }
        }

        if self.config.headless {
            // Read target_fps from engine state (runtime-mutable via UI/API).
            let target_fps = self
                .varda
                .as_ref()
                .map_or(self.config.target_fps, |varda| varda.target_fps());
            // Reasserted every iteration so the loop cannot be left in `Wait`
            // by any other code path; see the note in `resumed`.
            event_loop.set_control_flow(winit::event_loop::ControlFlow::Poll);
            // Headless: adaptive sleep-based pacing
            if target_fps > 0 {
                if let Some(deadline) = self.cadence_anchor {
                    let now = std::time::Instant::now();
                    if deadline > now {
                        std::thread::sleep(deadline - now);
                    }
                }
            }
            self.render_headless(event_loop);
            self.advance_cadence_anchor(target_fps);
        } else {
            // Windowed: the engine thread paces the show (see
            // `engine_thread`); the control window draws once it has drawn a
            // frame — every frame while a hand is on it or pictures move,
            // less often while the show stands still (see `ui_period`) — or
            // every tenth of a second without one, so the UI stays live
            // should the engine stop drawing.
            if self.engine.as_ref().is_some_and(|e| e.baton().is_gone()) {
                log::error!("The engine thread stopped: exiting");
                self.quit(event_loop);
                return;
            }
            let since = self.last_ui_frame.map(|at| at.elapsed());
            let quiet = since.is_none_or(|since| since >= UI_FALLBACK);
            if let Some(mixing) = self.mixing_now() {
                // The monitors mix frames: a frame for each refresh of the
                // window's screen, whether or not the show has drawn one
                // since (see `mixing_frame_due`).
                let due = super::mixing_frame_due(since, mixing.refresh);
                if due || quiet {
                    self.ui_due = false;
                    self.ui_frame_allowance = super::frame_allowance(self.ui_frame_period, mixing.refresh);
                    self.ui_frame_period = mixing.refresh;
                    if let Some(w) = self.window {
                        w.request_redraw();
                    }
                }
                let next = self
                    .last_ui_frame
                    .map_or_else(std::time::Instant::now, |at| at + mixing.refresh.mul_f64(0.9));
                event_loop.set_control_flow(winit::event_loop::ControlFlow::WaitUntil(
                    next.max(std::time::Instant::now()),
                ));
                return;
            }
            let period = self.ui_period();
            let rested = since.is_none_or(|since| since >= period);
            if (self.ui_due && rested) || quiet {
                self.ui_due = false;
                self.ui_frame_allowance = super::frame_allowance(self.ui_frame_period, period);
                self.ui_frame_period = period;
                if let Some(w) = self.window {
                    w.request_redraw();
                }
            }
            event_loop.set_control_flow(winit::event_loop::ControlFlow::WaitUntil(
                std::time::Instant::now() + UI_FALLBACK,
            ));
        }
    }

    /// The loop is ending. On macOS that includes Quit — ⌘Q, the Dock's
    /// Quit, a script's `quit` — which never sends the window
    /// `CloseRequested`: macOS closes the windows, winit calls this, and the
    /// process ends as soon as it returns. Without saving here a show quit
    /// that way lost everything since it was last saved (the show laptop,
    /// 2026-09-30: a channel and an output set up over two hours). Headless
    /// saves on its own way out (`render_headless`).
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if !self.config.headless && !self.shut_down {
            log::info!("Quit: saving workspace and exiting...");
            self.shut_down();
        }
        // The encoders of outgoing streams ended: one still waiting for its
        // viewer never learns that Nida has gone, and keeps its port (see
        // `end_outgoing_streams`). The show is saved by here.
        let ended = crate::renderer::subprocess::end_outgoing_streams();
        if ended > 0 {
            log::info!("Quit: {ended} outgoing stream encoder(s) ended");
        }
        // The stream inputs closed before the process ends: a thread still
        // inside the SRT library as its state is taken apart at exit
        // brought Nida down on its way out (see `stream::ended_within`).
        if let Some(varda) = self.varda.as_mut() {
            varda.stop_stream_inputs();
        }
        let left = crate::stream::ended_within(STREAMS_END);
        if left > 0 {
            log::warn!(
                "Quit: {left} stream input(s) still closing after {} s",
                STREAMS_END.as_secs()
            );
        }
        // Blackmagic captures stopped before the process ends — headless
        // too, whose Quit comes here without its shutdown flag.
        crate::decklink::input::shutdown();
        // Night Shift, if Nida holds it off, given back however it ends:
        // headless too, whose Quit (⌘Q, the Dock) comes here without its
        // shutdown flag (see `night_shift`).
        if let Some(kept) = self.night_shift.give_back_now() {
            log::info!("Quit: {kept:?}");
        }
        // The shader compiler's own tables go as the process ends, under a
        // thread still compiling (see `isf::compiler`): the compiles under
        // way are waited for, and the pipelines compiled ahead stop here.
        if !crate::isf::compiler::end_compiling(COMPILES_END) {
            log::warn!(
                "Quit: a shader is still being compiled after {} s",
                COMPILES_END.as_secs()
            );
        }
        // The process ends as this returns: the last lines into the log.
        crate::app::log_file::drain(std::time::Duration::from_secs(1));
        // A stream input that would not close in its time (a host name
        // being looked up, which nothing breaks off) is still inside its
        // library: the usual way out takes that library's state apart
        // under it, and Nida falls. All is saved and written: go without
        // taking anything apart.
        if left > 0 {
            // (Nothing more is waited for here: letting go of the whole
            // show first could itself wait on what will not end.)
            // Safety: ends the process at once; nothing runs after it.
            unsafe { libc::_exit(0) }
        }
    }
}

/// How long a quit waits for the stream inputs to have closed.
const STREAMS_END: std::time::Duration = std::time::Duration::from_secs(3);

/// How long a quit waits for the shaders being compiled.
const COMPILES_END: std::time::Duration = std::time::Duration::from_secs(5);

/// How long the control window goes without the engine thread drawing a
/// frame before it draws one anyway.
const UI_FALLBACK: std::time::Duration = std::time::Duration::from_millis(100);

/// The control window as it is asked for: filling the screen it opens on,
/// every time — as a double click on its title bar has it (macOS's zoom,
/// not a full-screen Space of its own). The size is the one it goes back
/// to when taken off the whole screen.
fn control_window() -> winit::window::WindowAttributes {
    crate::app::app_id::tagged(
        Window::default_attributes()
            .with_title("Nida")
            .with_inner_size(winit::dpi::LogicalSize::new(1920, 1080))
            .with_maximized(true),
        crate::app::app_id::MAIN,
    )
}

/// Whether an Esc pressed in a window of Nida's is meant for the output put
/// over the control window's screen: in the control window, which lies
/// under it, and in a panel's own window on that same screen. A panel's
/// window on another screen is in sight and in use — its Esc closes its own
/// menus, and an output put over the control window on purpose stays. (An
/// output's window, or a web page's: the show decides those.)
fn esc_is_for_the_cover(control_window: bool, panel_on_that_screen: bool) -> bool {
    control_window || panel_on_that_screen
}

/// Whether `event` is Esc going down — pressed, not held: one press takes
/// one output off, and a key held does not go on to the next.
fn is_esc_press(event: &WindowEvent) -> bool {
    matches!(event, WindowEvent::KeyboardInput { event, .. }
        if event.state.is_pressed()
            && !event.repeat
            && event.logical_key == winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape))
}

/// Whether `event` is a key or a mouse button going down (pressed, not
/// held).
fn is_press(event: &WindowEvent) -> bool {
    match event {
        WindowEvent::KeyboardInput { event, .. } => event.state.is_pressed() && !event.repeat,
        WindowEvent::MouseInput { state, .. } => state.is_pressed(),
        _ => false,
    }
}

/// An event on an output window (main thread, engine borrowed).
fn output_window_event(varda: &mut VardaApp, window_id: WindowId, event: WindowEvent) {
    // Interactive HTML window: forward input to the WebView and consume.
    #[cfg(feature = "html")]
    if varda.handle_interactive_event(window_id, &event) {
        return;
    }
    match event {
        // An output's window does not take the output away (see
        // `keep_output_window_by_id`): it stays as it is.
        WindowEvent::CloseRequested => {
            if let Some(name) = varda.keep_output_window_by_id(window_id) {
                log::info!("Output window '{name}' asked to close: the output is kept");
            }
        }
        WindowEvent::Resized(new_size) => {
            varda.resize_output_window_by_id(window_id, new_size);
        }
        WindowEvent::Moved(position) => {
            varda.move_output_window_by_id(window_id, position);
        }
        WindowEvent::Occluded(hidden) => {
            varda.occlude_output_window_by_id(window_id, hidden);
        }
        // Esc on an output set to the control window's screen takes it off,
        // like leaving a slideshow: the way out when one lands there. Set to
        // a screen of its own it stays (see `take_output_off_screen_by_id`).
        WindowEvent::KeyboardInput { event, .. }
            if event.state.is_pressed()
                && !event.repeat
                && event.logical_key
                    == winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape) =>
        {
            if let Some(name) = varda.take_output_off_screen_by_id(window_id) {
                log::info!("Output '{name}' taken off its screen (Esc)");
            }
        }
        _ => {}
    }
}

impl UIRunner {
    /// Save the show and end the app.
    fn quit(&mut self, event_loop: &ActiveEventLoop) {
        self.shut_down();
        event_loop.exit();
    }

    /// Save the show and stop the API — once, however the windowed app ends:
    /// its window closed, or Quit (see `exiting`). The engine thread is
    /// stopped first, so nothing draws into windows that are going.
    pub(super) fn shut_down(&mut self) {
        if std::mem::replace(&mut self.shut_down, true) {
            return;
        }
        // The clicker's keys given back to the other apps (see
        // `crate::clicker`).
        if !self.config.headless {
            crate::clicker::stop();
        }
        if let Some(engine) = self.engine.take() {
            if let Some(app) = engine.stop() {
                self.varda = Some(app);
            }
        }
        // A zoom changed and not yet handed over to be written — still
        // changing, or its frame's keeping not come round — goes now.
        self.keep_zoom(true);
        if let Some(varda) = self.varda.as_mut() {
            if let Err(e) = varda.save_workspace(&self.layout) {
                log::error!("{e}");
            }
            varda.refuse_commands();
        }
        // Blackmagic captures stopped before the process ends: quit from
        // macOS ends it straight after this, the captures never closed.
        crate::decklink::input::shutdown();
        // A Save As that landed as Nida quit moved the show: it is the one
        // to open next time, the Recent list written before Nida goes.
        if !self.config.headless {
            self.show_moved();
            if let Some(varda) = self.varda.as_mut() {
                varda.flush_saves();
            }
        }
        if let Some(api) = self.api_handle.take() {
            api.shutdown();
        }
        // Night Shift, if Nida holds it off, given back (see `night_shift`).
        if let Some(kept) = self.night_shift.give_back_now() {
            log::info!("Quit: {kept:?}");
        }
    }
}

#[cfg(test)]
mod tests {

    /// Esc is taken for the output over the control window's screen only in
    /// a window lying under it; and a panel's window lies under it only on
    /// that very screen, known.
    #[test]
    fn esc_is_for_the_cover_only_in_a_window_under_it() {
        use super::esc_is_for_the_cover;
        use super::super::panel_windows::same_display;
        assert!(esc_is_for_the_cover(true, false), "the control window lies under it");
        assert!(esc_is_for_the_cover(false, true), "a panel's window on that screen too");
        assert!(!esc_is_for_the_cover(false, false), "any other window keeps its Esc");
        assert!(same_display(Some(7), Some(7)));
        assert!(!same_display(Some(3), Some(7)), "a panel's window on another screen");
        assert!(!same_display(None, Some(7)), "its screen not known: kept");
        assert!(!same_display(Some(7), None));
        assert!(!same_display(None, None), "neither known: kept");
    }
    /// The control window is asked for filling its screen — not as a
    /// full-screen Space, which hides the menu bar and the other windows.
    #[test]
    fn the_control_window_opens_filling_its_screen() {
        let asked = super::control_window();
        assert!(asked.maximized);
        assert!(asked.fullscreen.is_none());
        assert_eq!(asked.title, "Nida");
    }
}
