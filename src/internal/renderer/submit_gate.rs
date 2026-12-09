//! Submits kept clear of a surface's configure.
//!
//! wgpu waits for the GPU to finish before it configures a surface, then
//! refuses the configure if the queue holds work again — "Failed to wait for
//! GPU to come idle before reconfiguring the Surface" — which can only be
//! another thread submitting meanwhile (wgpu-core `Device::configure_surface`).
//! The surface keeps its old size. The engine submits from a thread of its own
//! every few milliseconds, so a control window resized while it ran kept its
//! old size, and egui, laid out for the new one, drew beyond it: a scissor rect
//! outside the render target, in the encoder and again at the submit — three
//! GPU errors at every step of a resize.
//!
//! Every submit holds a [`SubmitGate`] shared and a configure holds it alone:
//! the configure waits for the submits under way, wgpu waits for the GPU, and
//! no submit starts until the surface has its new size. The submits wait that
//! long — the GPU's work in flight, a frame or two — on a resize, a move to
//! another screen or a change of present mode only.
//!
//! A submit is not only `Queue::submit`. Asking the queue to say when its
//! work is done (`Queue::on_submitted_work_done`) first submits whatever was
//! written to it and not yet submitted — a clip's picture, a uniform, the
//! control window's vertices, from whichever thread — and the engine asks at
//! the end of every frame. And presenting a frame (`Queue::present`) submits
//! too, on Metal every time: wgpu puts the frame's texture in its "present"
//! state before handing it over, and on Metal that transition is never
//! skipped, though the render's submit made it already (wgpu-core
//! `prepare_surface_texture_for_present`; the Metal backend's ordered uses
//! leave `PRESENT` out) — every output's presenter thread and the control
//! window, each frame. Both go through the gate as well
//! ([`SubmitGate::when_done`], [`SubmitGate::present`]): outside it, a
//! configure still met a submit now and then (KJ's Mac, seven times in three
//! weeks of logs, twice in a show: "GPU error: … Failed to wait for GPU to
//! come idle").
//!
//! The gate is the outermost lock: nothing is waited for while it is held
//! but wgpu and the GPU, and no callback Nida gives wgpu takes it.

use std::sync::{Arc, PoisonError, RwLock};

/// Shared by every clone of a `GpuContext`, as its queue is.
#[derive(Clone, Default)]
pub struct SubmitGate {
    gate: Arc<RwLock<()>>,
}

impl SubmitGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Submit `command_buffers` to `queue` — while a surface is being
    /// configured, once it has been.
    #[allow(clippy::disallowed_methods)] // the submit every other one goes through
    pub fn submit(
        &self,
        queue: &wgpu::Queue,
        command_buffers: impl IntoIterator<Item = wgpu::CommandBuffer>,
    ) -> wgpu::SubmissionIndex {
        // Collected first, so an iterator that finishes encoders does so
        // without holding up a configure.
        let command_buffers: Vec<wgpu::CommandBuffer> = command_buffers.into_iter().collect();
        let _submitting = self.gate.read().unwrap_or_else(PoisonError::into_inner);
        queue.submit(command_buffers)
    }

    /// Have `done` called once the GPU has finished what `queue` holds —
    /// and what was written to it since its last submit, which wgpu submits
    /// here: a submit like any other, kept clear of a configure.
    #[allow(clippy::disallowed_methods)] // the ask every other one goes through
    pub fn when_done(&self, queue: &wgpu::Queue, done: impl FnOnce() + Send + 'static) {
        let _submitting = self.gate.read().unwrap_or_else(PoisonError::into_inner);
        queue.on_submitted_work_done(done);
    }

    /// Hand `frame` to its screen — which, on Metal, submits (see the
    /// module's words): kept clear of a configure as any submit is.
    #[allow(clippy::disallowed_methods)] // the present every other one goes through
    pub fn present(&self, queue: &wgpu::Queue, frame: wgpu::SurfaceTexture) {
        let _submitting = self.gate.read().unwrap_or_else(PoisonError::into_inner);
        queue.present(frame);
    }

    /// Configure `surface` with no submit from any thread meanwhile.
    #[allow(clippy::disallowed_methods)] // the configure every other one goes through
    pub fn configure(
        &self,
        device: &wgpu::Device,
        surface: &wgpu::Surface<'_>,
        config: &wgpu::SurfaceConfiguration,
    ) {
        let _alone = self.gate.write().unwrap_or_else(PoisonError::into_inner);
        surface.configure(device, config);
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use crate::renderer::context::GpuContext;
    use objc2::runtime::AnyObject;
    use objc2::{Encode, Encoding};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[repr(C)]
    struct CgSize {
        width: f64,
        height: f64,
    }

    // SAFETY: laid out as CoreGraphics' `CGSize`.
    unsafe impl Encode for CgSize {
        const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
    }

    /// A surface on a bare `CAMetalLayer` — a window's surface, without the
    /// window — and the layer.
    fn layer_surface(gpu: &GpuContext) -> (wgpu::Surface<'static>, *mut AnyObject) {
        // SAFETY: a new layer, never released, so it outlives the surface.
        unsafe {
            let layer: *mut AnyObject = objc2::msg_send![objc2::class!(CAMetalLayer), new];
            let surface = gpu
                .instance
                .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::CoreAnimationLayer(layer.cast()))
                .expect("a surface on a CAMetalLayer");
            (surface, layer)
        }
    }

    /// The width of the pictures the layer hands out. wgpu's own surface
    /// texture reports the width asked for even when it refused the
    /// configure, so the layer is what tells.
    fn drawable_width(layer: *mut AnyObject) -> u32 {
        // SAFETY: `layer` is a live CAMetalLayer (see `layer_surface`).
        let size: CgSize = unsafe { objc2::msg_send![layer, drawableSize] };
        size.width as u32
    }

    /// The engine's frames: a few passes over a 4K target, two frames in
    /// flight, until `drawing` goes false.
    fn draw_like_the_engine(gpu: &GpuContext, drawing: &AtomicBool) {
        let target = gpu.create_compositing_texture(3840, 2160);
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let mut in_flight = VecDeque::new();
        while drawing.load(Ordering::Relaxed) {
            let mut encoder = gpu
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            for _ in 0..4 {
                encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: None,
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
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
            }
            in_flight.push_back(gpu.submit([encoder.finish()]));
            if in_flight.len() > 2 {
                let _ = gpu.device.poll(wgpu::PollType::Wait {
                    submission_index: in_flight.pop_front(),
                    timeout: None,
                });
            }
        }
    }

    /// The end of the engine's frames: something written to the queue since
    /// its last submit — a clip's picture, a uniform — and the GPU asked to
    /// say when it has finished, until `drawing` goes false.
    fn end_frames_like_the_engine(gpu: &GpuContext, drawing: &AtomicBool) {
        let written = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 256,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        while drawing.load(Ordering::Relaxed) {
            gpu.queue.write_buffer(&written, 0, &[0_u8; 256]);
            gpu.when_work_done(|| {});
            let _ = gpu.device.poll(wgpu::PollType::Poll);
            std::thread::sleep(std::time::Duration::from_micros(100));
        }
    }

    /// On Metal a present is a submit: with the queue empty — the frame's
    /// drawing submitted and finished — presenting the frame leaves work on
    /// it. That is why presents go through the gate; should wgpu stop
    /// submitting there, this says so, and the gate's hold on presents can
    /// go.
    #[test]
    fn a_present_puts_work_on_the_queue() {
        let Ok(gpu) = GpuContext::new_headless() else {
            return;
        };
        let (surface, _layer) = layer_surface(&gpu);
        let caps = surface.get_capabilities(&gpu.adapter);
        gpu.configure_surface(
            &surface,
            &wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format: caps.formats[0],
                width: 640,
                height: 360,
                present_mode: wgpu::PresentMode::Fifo,
                alpha_mode: caps.alpha_modes[0],
                color_space: wgpu::SurfaceColorSpace::Auto,
                view_formats: vec![],
                desired_maximum_frame_latency: 2,
            },
        );
        let faults = gpu.errors.fault_count();
        let (mut presented, mut left_work) = (0, 0);
        for _ in 0..6 {
            let (wgpu::CurrentSurfaceTexture::Success(frame)
            | wgpu::CurrentSurfaceTexture::Suboptimal(frame)) = surface.get_current_texture()
            else {
                continue;
            };
            let view = frame
                .texture
                .create_view(&wgpu::TextureViewDescriptor::default());
            let mut encoder = gpu
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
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
            gpu.submit([encoder.finish()]);
            let drawn = gpu.device.poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            });
            assert!(
                drawn.is_ok_and(|status| status.is_queue_empty()),
                "the frame's drawing finished, the queue empty"
            );
            gpu.present(frame);
            presented += 1;
            // Looked at straight away: the present's own work is slight, and
            // soon done.
            if gpu
                .device
                .poll(wgpu::PollType::Poll)
                .is_ok_and(|status| !status.is_queue_empty())
            {
                left_work += 1;
            }
        }
        assert!(presented > 0, "no frame to present");
        assert!(
            left_work > 0,
            "{presented} presents, none left work on the queue: a present no longer submits"
        );
        assert_eq!(gpu.errors.fault_count(), faults, "{:?}", gpu.errors.take_faults());
    }

    /// A window resized while the engine draws takes each new size, with no
    /// GPU error: the engine submits from a thread of its own, and wgpu
    /// refuses a configure that meets a submit from another thread.
    #[test]
    fn a_surface_takes_its_new_size_while_another_thread_keeps_submitting() {
        resized_beside(draw_like_the_engine);
    }


    /// And while the engine ends its frames: asked to say when its work is
    /// done, the queue submits what was written to it since — a submit no
    /// `Queue::submit` made, which a configure met all the same (KJ's Mac,
    /// 16 Nov – 3 Dec 2026: seven times "Failed to wait for GPU to come idle
    /// before reconfiguring the Surface", the window or the output left its
    /// old size).
    #[test]
    fn a_surface_takes_its_new_size_while_another_thread_asks_when_its_work_is_done() {
        resized_beside(end_frames_like_the_engine);
    }

    /// A surface configured thirty times, each a new size, while `beside`
    /// runs on a thread of its own: every size taken, no GPU error.
    fn resized_beside(beside: fn(&GpuContext, &AtomicBool)) {
        let Ok(gpu) = GpuContext::new_headless() else {
            return;
        };
        let (surface, layer) = layer_surface(&gpu);
        let caps = surface.get_capabilities(&gpu.adapter);
        let mut config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: caps.formats[0],
            width: 1280,
            height: 720,
            present_mode: wgpu::PresentMode::Fifo,
            alpha_mode: caps.alpha_modes[0],
            color_space: wgpu::SurfaceColorSpace::Auto,
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        gpu.configure_surface(&surface, &config);
        assert_eq!(drawable_width(layer), 1280);

        let drawing = Arc::new(AtomicBool::new(true));
        let engine = std::thread::spawn({
            let gpu = gpu.clone();
            let drawing = Arc::clone(&drawing);
            move || beside(&gpu, &drawing)
        });
        std::thread::sleep(std::time::Duration::from_millis(50));

        let faults = gpu.errors.fault_count();
        let mut kept = Vec::new();
        for step in 1..=30 {
            config.width = 1280 + step * 16;
            gpu.configure_surface(&surface, &config);
            let width = drawable_width(layer);
            if width != config.width {
                kept.push((config.width, width));
            }
        }
        drawing.store(false, Ordering::Relaxed);
        engine.join().expect("the drawing thread");

        assert!(kept.is_empty(), "widths asked for, and kept: {kept:?}");
        assert_eq!(
            gpu.errors.fault_count(),
            faults,
            "{:?}",
            gpu.errors.take_faults()
        );
    }
}
