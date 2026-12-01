//! Pictures as their code values, for the screens that draw them at another
//! size than they are.
//!
//! A screen that fits Main — or a bus, or an input — into fewer pixels than
//! the picture has shows, in each of its pixels, the average of those it
//! covers. Taken on light, as Nida holds its pictures, fine dark strokes on
//! a light ground come out pale and thin (an LED wall's centre screen on
//! Fit, 29 Nov: a 3840×2160 programme into 2560×896 was "a bit blurry";
//! on Part of the picture, at its own pixels, "crisp and sharp"). So such a
//! picture is copied once a frame as its code values (sRGB) and the screen
//! filters the copy and makes what comes of it light again (`coded` in
//! polygon.wgsl): the GPU's samples then mix code values, as a resize of
//! the picture would.
//!
//! The copy is of the picture AS A SCREEN SHOWS IT (`coded_as_shown`): its
//! colours as they are held, no more than white, whatever the picture says
//! of how solid it is — a screen shows no transparency, and draws a glow
//! that lies where nothing is solid, a black a look has lifted, a layer's
//! own colour, all as they are. So any picture a screen can show can be
//! copied, and the copy shows what the picture did.
//!
//! A copy is of what a screen NAMES — Main, an input, a bus — not of the
//! texture that held it the frame before: a bus's picture is in another
//! texture while it fades or has a lower third over it, and Main's is an
//! input's own while that input alone shows. Named so, the copy is there
//! through every such change; asked for by texture, a screen would filter
//! light for a frame at each one, and its text would flicker in weight.
//! Names that stand for one texture this frame — five buses that all show
//! Main — share one copy.
//!
//! Copies are made as the outputs' frame begins, of this frame's pictures,
//! for what screens asked for while they were last drawn — so from the
//! frame after a screen first asks (that one frame it filters light) — and
//! for [`KEPT`] frames after the last time one asked: an output drawn less
//! often than Main must not find its copy gone every other time. What
//! sends its frames on — a recording, a stream — asks before the copies
//! are made (`VardaApp::ask_for_plain_outputs`): its first frame is in the
//! file, and is filtered as every later one.

use crate::engine::value::render::OutputSource;
use crate::renderer::blit::BlitPipeline;
use crate::renderer::context::GpuContext;

/// Frames a copy is still made after the last screen asked for it: two
/// seconds at 60.
const KEPT: u64 = 120;

/// One named picture's copy.
struct Made {
    source: OutputSource,
    /// The frame it was last asked for in.
    asked: u64,
    /// The frame its copy is of (0: none yet).
    of: u64,
    /// The texture its name stood for that frame.
    picture: Option<wgpu::Texture>,
    /// Its copy — or `None` and `same_as`: the one before it in the list
    /// whose name stood for the same texture that frame, and whose copy
    /// this one shares.
    copy: Option<(wgpu::Texture, wgpu::TextureView)>,
    same_as: Option<usize>,
}

pub(crate) struct ScreenCopies {
    /// Whether any is made, as `NIDA_SCREENS_CODED` said when Nida started:
    /// they are, but for `0` — a screen then filters light, as before.
    on: bool,
    /// The outputs' frames counted (see `make`).
    frame: u64,
    /// What draws the copies; built the first time one is made.
    pipeline: Option<BlitPipeline>,
    made: Vec<Made>,
    /// What screens asked for since the copies were last made: said while
    /// the outputs are drawn, with this lent out.
    asked: std::sync::Mutex<Vec<OutputSource>>,
    /// That list as `make` reads it (kept, for its room).
    asked_last: Vec<OutputSource>,
}

impl Default for ScreenCopies {
    fn default() -> Self {
        Self {
            on: said(std::env::var("NIDA_SCREENS_CODED").ok().as_deref()),
            frame: 0,
            pipeline: None,
            made: Vec::new(),
            asked: std::sync::Mutex::new(Vec::new()),
            asked_last: Vec::new(),
        }
    }
}

/// Whether screens filter copies as code values, as `NIDA_SCREENS_CODED`
/// says (`said`): they do, but for `0`.
fn said(said: Option<&str>) -> bool {
    said.is_none_or(|s| s.trim() != "0")
}

impl ScreenCopies {
    /// Screens that draw a picture scaled filter its copy as code values,
    /// or — not `on` — its light, as `NIDA_SCREENS_CODED=0` has it: from the
    /// outputs' next frame.
    pub(crate) fn set_on(&mut self, on: bool) {
        self.on = on;
    }

    /// How many names a copy is kept for, and how many copies those are
    /// (names that stand for one texture share one).
    pub(crate) fn kept(&self) -> (usize, usize) {
        (
            self.made.len(),
            self.made.iter().filter(|made| made.copy.is_some()).count(),
        )
    }

    /// As the outputs' frame begins, every picture is as this frame has it:
    /// a copy as code values is made of each that a screen asked for lately.
    /// `resolve` gives the picture a name stands for this frame (`None`: no
    /// such picture, and no copy this frame).
    pub(crate) fn make<'a>(
        &mut self,
        context: &GpuContext,
        resolve: impl Fn(&OutputSource) -> Option<&'a wgpu::TextureView>,
    ) {
        self.frame += 1;
        let frame = self.frame;
        std::mem::swap(
            &mut *self
                .asked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            &mut self.asked_last,
        );
        // (Told not to filter, `of` notes no asking: there are none here.)
        let on = self.on;
        for source in self.asked_last.drain(..) {
            if let Some(made) = self.made.iter_mut().find(|made| made.source == source) {
                made.asked = frame;
            } else {
                log::info!("[SCREENS] {source:?} is drawn scaled by a screen: copied as code values each frame");
                self.made.push(Made {
                    source,
                    asked: frame,
                    of: 0,
                    picture: None,
                    copy: None,
                    same_as: None,
                });
            }
        }
        self.made.retain(|made| {
            let kept = on && frame - made.asked <= KEPT;
            if !kept {
                log::info!("[SCREENS] {:?} is no longer drawn scaled: its copy let go", made.source);
            }
            kept
        });
        if self.made.is_empty() {
            return;
        }
        let pipeline = match &mut self.pipeline {
            Some(pipeline) => pipeline,
            empty => match BlitPipeline::new(&context.device, context.compositing_format) {
                Ok(made) => empty.insert(made),
                Err(e) => {
                    log::warn!("A screen that draws a picture scaled filters it as light: {e}");
                    return;
                }
            },
        };
        pipeline.set_coded_copy_as_shown(&context.queue);
        let mut encoder = context
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Screen Copies Encoder"),
            });
        for at in 0..self.made.len() {
            let Some(picture) = resolve(&self.made[at].source) else {
                self.made[at].picture = None;
                continue;
            };
            let texture = picture.texture();
            // A name before this one that stands for the same texture this
            // frame has its copy made already: shared.
            let same = self.made[..at]
                .iter()
                .position(|made| made.of == frame && made.same_as.is_none() && made.picture.as_ref() == Some(texture));
            let made = &mut self.made[at];
            made.picture = Some(texture.clone());
            made.same_as = same;
            made.of = frame;
            if same.is_some() {
                made.copy = None;
                continue;
            }
            let size = (texture.width(), texture.height());
            let fits = made
                .copy
                .as_ref()
                .is_some_and(|(texture, _)| (texture.width(), texture.height()) == size);
            if !fits {
                let texture = context.create_compositing_texture(size.0, size.1);
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                made.copy = Some((texture, view));
            }
            let Some((_, target)) = made.copy.as_ref() else {
                continue;
            };
            let bind = pipeline.create_bind_group(&context.device, picture);
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Screen Copy"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pipeline.render(&mut pass, &bind);
        }
        context.submit(Some(encoder.finish()));
    }

    /// What `source` names is asked for: its copy is made the next time
    /// copies are — this frame's, asked before they are (as an output that
    /// sends its frames on is: see `VardaApp::ask_for_plain_outputs`), or
    /// the outputs' next frame's, asked as a screen is drawn.
    pub(crate) fn ask(&self, source: &OutputSource) {
        if !self.on {
            return;
        }
        let mut asked = self
            .asked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !asked.contains(source) {
            asked.push(source.clone());
        }
    }

    /// The copy of what `source` names, of this frame — and the asking for
    /// it: it is made from the outputs' next frame on. `None` till then, and
    /// when none is made at all.
    pub(crate) fn of(&self, source: &OutputSource) -> Option<&wgpu::TextureView> {
        if !self.on {
            return None;
        }
        self.ask(source);
        let made = self
            .made
            .iter()
            .find(|made| made.source == *source && made.of == self.frame)?;
        let holder = made.same_as.map_or(made, |at| &self.made[at]);
        holder.copy.as_ref().map(|(_, view)| view)
    }
}

#[cfg(test)]
mod tests {
    /// Copies are made unless `NIDA_SCREENS_CODED` is 0.
    #[test]
    fn screens_filter_copies_unless_told_not_to() {
        use super::said;
        assert!(said(None));
        assert!(said(Some("1")));
        assert!(said(Some("")));
        assert!(!said(Some("0")));
        assert!(!said(Some(" 0 ")));
    }
}
