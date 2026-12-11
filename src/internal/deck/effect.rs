//! Effect (ISF filter) implementation and `PassBuffer` for multi-pass effects.

use super::source::load_imported_textures;
use super::{Deck, Effect, PassBuffer};
use crate::isf::{compile_glsl_to_spirv, ISFPass, ISFShader};
use crate::params::ShaderParams;
use crate::renderer::{GpuContext, ISFUniforms, UnifiedPipeline};
use anyhow::{Context, Result};
use std::collections::HashMap;

impl Effect {
    /// Create a new effect from an ISF filter shader.
    ///
    /// Targets `compositing_format`, the same as channel and master effects, so
    /// an effect behaves identically at any of the three tiers. See
    /// spec/unified-color-pipeline.md.
    ///
    /// # Errors
    ///
    /// Returns an error if the ISF fragment source fails to compile to SPIR-V,
    /// or if the render pipeline cannot be created for the target format.
    pub fn new(context: &GpuContext, shader: ISFShader) -> Result<Self> {
        Self::new_with_format(context, shader, context.compositing_format)
    }

    /// Compile ahead the pipeline [`Self::new`] will ask for `shader` as an
    /// effect's — the pipeline alone: no buffers, no pass textures, no
    /// picture read (see `UnifiedPipeline::compile_ahead`, which says what
    /// comes back).
    ///
    /// # Errors
    ///
    /// When the shader cannot be compiled, or the GPU will not have it.
    pub fn compile_ahead(context: &GpuContext, shader: &ISFShader) -> Result<bool> {
        let spirv = compile_glsl_to_spirv(&shader.fragment_source, &shader.name())
            .context("Failed to compile filter shader to SPIR-V")?;
        let passes = shader.metadata.passes.iter().flatten();
        UnifiedPipeline::compile_ahead(
            context,
            &spirv,
            context.compositing_format,
            true,
            passes.filter(|pass| pass.target.is_some()).count(),
            super::source::imported_ahead(&shader.metadata, shader.file_path.as_deref())?,
            shader.metadata.preprocessors.len(),
        )
    }

    /// Create a new effect with a specific target format
    ///
    /// # Errors
    ///
    /// Returns an error if the ISF fragment source fails to compile to SPIR-V,
    /// or if the render pipeline cannot be created for `target_format`.
    pub fn new_with_format(
        context: &GpuContext,
        shader: ISFShader,
        target_format: wgpu::TextureFormat,
    ) -> Result<Self> {
        let spirv = compile_glsl_to_spirv(&shader.fragment_source, &shader.name())
            .context("Failed to compile filter shader to SPIR-V")?;

        let passes: Vec<ISFPass> = shader.metadata.passes.clone().unwrap_or_default();
        let num_passes = passes.iter().filter(|p| p.target.is_some()).count();

        // Load ISF IMPORTED images
        let imported_textures =
            load_imported_textures(&shader.metadata, shader.file_path.as_deref(), context)?;

        // Create preprocessor texture slots from ISF PREPROCESSORS declarations
        let preprocessor_textures: Vec<crate::deck::PreprocessorSlot> = shader
            .metadata
            .preprocessors
            .iter()
            .map(|pp| {
                // Create a 1×1 placeholder texture (will be resized when analyzer provides data)
                let texture = context.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some(&format!("Preprocessor: {}", pp.name)),
                    size: wgpu::Extent3d {
                        width: 1,
                        height: 1,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    // Data texture (packed analyzer output) — NOT part of the
                    // color path. Format is the encoding; do not make this float.
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                });
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                crate::deck::PreprocessorSlot {
                    name: pp.name.clone(),
                    analyzer_type: pp.preprocessor_type.clone(),
                    options: pp.options.clone(),
                    texture,
                    view,
                }
            })
            .collect();

        let pipeline = UnifiedPipeline::kept(
            context,
            &spirv,
            target_format,
            true, // has_input_image — it's a filter
            num_passes,
            imported_textures.len(),
            preprocessor_textures.len(),
        )
        .context("Failed to create effect pipeline")?;

        // Create pass buffers for multi-pass effects
        let width = 1920u32; // Internal resolution
        let height = 1080u32;
        let mut pass_buffers = HashMap::new();

        for pass in &passes {
            let target_name = match &pass.target {
                Some(name) => name.clone(),
                None => continue,
            };

            // A target that is the effect's input as code values is one
            // texture, a single clear texel till it is wanted and then the
            // input's size (see `copy_input_as_coded`).
            let coded_input = pass.coded_input == Some(true);
            let (pass_width, pass_height) = if coded_input {
                (1, 1)
            } else {
                (
                    Deck::parse_size_expression(pass.width.as_deref(), width),
                    Deck::parse_size_expression(pass.height.as_deref(), height),
                )
            };
            let is_persistent = pass.persistent.unwrap_or(false);

            // Pass buffers follow the effect's own target format so a deck,
            // channel, and master instance of the same shader behave identically.
            let format = target_format;

            let tex_a = context.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(&format!("Effect Pass Buffer A: {target_name}")),
                size: wgpu::Extent3d {
                    width: pass_width,
                    height: pass_height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view_a = tex_a.create_view(&wgpu::TextureViewDescriptor::default());

            // Double-buffered whether persistent or not — see the note in
            // source.rs: a single-textured pass target aliases COLOR_TARGET with
            // RESOURCE in its own pass and wgpu rejects it.
            let (tex_b, view_b) = if coded_input {
                // (Never bound in the pass that writes it: that pass is the
                // engine's own.)
                (None, None)
            } else {
                let tex = context.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some(&format!("Effect Pass Buffer B: {target_name}")),
                    size: wgpu::Extent3d {
                        width: pass_width,
                        height: pass_height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                });
                let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
                (Some(tex), Some(view))
            };

            pass_buffers.insert(
                target_name.clone(),
                PassBuffer {
                    name: target_name,
                    texture_a: tex_a,
                    view_a,
                    texture_b: tex_b,
                    view_b,
                    persistent: is_persistent,
                    read_idx: 0,
                },
            );
        }

        // A filter that makes its targets anew each frame has its passes
        // drawn in their turn (see `apply_passes`): a uniform buffer for each.
        let in_turn = num_passes > 0
            && passes
                .iter()
                .all(|pass| pass.target.is_none() || !pass.persistent.unwrap_or(false));
        let pass_uniform_buffers = if in_turn {
            passes
                .iter()
                .map(|_| {
                    context.device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("Effect Pass Uniforms"),
                        size: std::mem::size_of::<ISFUniforms>() as u64,
                        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    })
                })
                .collect()
        } else {
            Vec::new()
        };

        // Initialize parameters from shader inputs
        let inputs = shader.metadata.inputs.as_deref().unwrap_or(&[]);
        let params = ShaderParams::from_inputs(inputs);
        let phase_inputs_config = shader.metadata.phase_inputs.clone();

        let uuid = crate::deck::generate_short_uuid();
        let param_prefix = format!("fx_{uuid}");
        let pointwise = shader.is_pointwise();
        // What draws a `CODED_INPUT` target is taken with the effect (the
        // device's one, compiled for the first such effect), not in the
        // frame its settings first want it.
        let coded_copy = passes
            .iter()
            .any(|pass| pass.coded_input == Some(true))
            .then(|| context.layer_copy(target_format))
            .flatten();
        let bundled_transform = is_bundled_transform(&shader);
        let bundled_crop = is_bundled_crop(&shader);
        let bundled_cutout = is_bundled_cutout(&shader);
        if matches!(shader.name().as_str(), "crop" | "transform") && !bundled_transform && !bundled_crop {
            log::warn!(
                "[SHADERS] {name}.fs in use ({path}) is not the one this Nida was built with: it is \
                 run as it is written (one sample a pixel), never left out at rest or done by the \
                 pass that draws the picture",
                name = shader.name(),
                path = shader.file_path.as_deref().unwrap_or("no file")
            );
        }

        Ok(Self {
            uuid,
            param_prefix,
            shader,
            pipeline,
            enabled: true,
            params,
            pass_buffers,
            passes,
            target_format,
            imported_textures,
            preprocessor_textures,
            phase_accumulators: [0.0; 4],
            phase_inputs_config,
            pass_uniform_buffers,
            runs: 0,
            pointwise,
            bundled_transform,
            bundled_crop,
            bundled_cutout,
            coded_copy,
            coded_input: crate::deck::coded_input_said(),
            on_layer: false,
            screen_probe: None,
            given_till: None,
            given: None,
            mask: None,
            mask_on: crate::engine::value::mask::Affine::IDENTITY,
            mask_pass: None,
            show_path: None,
            offline: None,
            carried: std::collections::BTreeSet::new(),
        })
    }

    /// Why its shader could not be loaded, when the effect is kept offline.
    pub fn offline(&self) -> Option<&str> {
        self.offline.as_deref()
    }

    /// Kept offline, as saved, for `why`.
    pub(crate) fn set_offline(&mut self, why: String) {
        self.offline = Some(why);
    }

    /// The effect's name: its shader's, or — kept offline — the missing
    /// shader file's.
    pub fn name(&self) -> String {
        match (&self.offline, &self.show_path) {
            (Some(_), Some(path)) => std::path::Path::new(path).file_stem().map_or_else(
                || self.shader.name(),
                |stem| stem.to_string_lossy().into_owned(),
            ),
            _ => self.shader.name(),
        }
    }

    /// The shader's path as a save writes it: the file this effect was made
    /// from, or the show's own when this copy's shader of the same name
    /// stood in for a file gone — written back as it was, so the Nida that
    /// has the file there still finds it.
    pub fn saved_path(&self) -> &str {
        self.show_path
            .as_deref()
            .or(self.shader.file_path.as_deref())
            .unwrap_or_default()
    }

    /// Keep `path`, the show's, as the one [`Effect::saved_path`] gives.
    pub(crate) fn keep_show_path(&mut self, path: String) {
        self.show_path = Some(path);
    }

    /// Keep a copy of the picture this effect is given for `for_ms` more,
    /// for the settings window to show (see `given_till`); none: no longer.
    pub fn show_given(&mut self, for_ms: u32) {
        if for_ms == 0 {
            self.given_till = None;
            self.given = None;
        } else {
            self.given_till = Some(
                std::time::Instant::now() + std::time::Duration::from_millis(u64::from(for_ms)),
            );
        }
    }

    /// The copy of the picture this effect is given, while one is asked for
    /// and made (see `given_till`). None as soon as its time is over,
    /// whether the effect has been drawn since or not.
    pub fn given_view(&self) -> Option<&wgpu::TextureView> {
        let till = self.given_till?;
        (std::time::Instant::now() < till)
            .then(|| self.given.as_ref().map(|given| &given.view))
            .flatten()
    }

    /// Whether a copy of what it is given is asked for now.
    pub fn given_asked(&self) -> bool {
        self.given_till.is_some_and(|till| std::time::Instant::now() < till)
    }

    /// Draw `input_view` into the copy (see `given_till`), made to its size
    /// and kind.
    fn copy_given(
        &mut self,
        context: &crate::renderer::context::GpuContext,
        input_view: &wgpu::TextureView,
        cmd_buffers: &mut Vec<wgpu::CommandBuffer>,
    ) {
        let from = input_view.texture();
        let (size, format) = (from.size(), from.format());
        if self
            .given
            .as_ref()
            .is_none_or(|given| given.texture.size() != size || given.texture.format() != format)
        {
            let Ok(blit) = crate::renderer::blit::BlitPipeline::with_blend(
                &context.device,
                format,
                wgpu::BlendState::REPLACE,
            ) else {
                return;
            };
            let texture = context.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("Effect: the picture as given"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            self.given = Some(super::GivenCopy {
                texture,
                view,
                blit,
            });
        }
        let Some(given) = self.given.as_ref() else {
            return;
        };
        let bind = given.blit.create_bind_group(&context.device, input_view);
        let mut encoder = context
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Effect As Given"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Effect As Given"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &given.view,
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
            given.blit.render(&mut pass, &bind);
        }
        cmd_buffers.push(encoder.finish());
    }

    /// Frames this effect has been run on a deck. Neutral crop and transform
    /// are skipped, so theirs stays at zero until a setting moves.
    pub fn runs(&self) -> u64 {
        self.runs
    }

    /// This effect's stable UUID.
    pub fn uuid(&self) -> &str {
        &self.uuid
    }

    /// The cached `fx_{uuid}` prefix modulation targets are keyed under.
    pub fn param_prefix(&self) -> &str {
        &self.param_prefix
    }

    /// Whether this is crop or transform with nothing modulating it: a pure
    /// function of its settings, so its output only changes when they do.
    /// Nida's own two only: a workspace's shader of either name may do
    /// anything — tint the picture at rest, move as time goes.
    pub fn is_static_framing(&self, modulation: &crate::modulation::ModulationEngine) -> bool {
        (self.bundled_crop || self.bundled_transform)
            && !self.is_modulated(modulation)
            && self.mask.is_none()
    }

    /// Whether any modulation targets one of this effect's parameters.
    fn is_modulated(&self, modulation: &crate::modulation::ModulationEngine) -> bool {
        let key = format!("{}:", self.param_prefix);
        modulation
            .assignments
            .iter()
            .any(|(target, mods)| !mods.is_empty() && target.starts_with(&key))
    }

    /// Whether this is crop or transform at its neutral settings with nothing
    /// modulating it: every pixel stays where it was and as opaque as it came
    /// in (see [`Deck::covers_frame`]). Every new deck carries both, so without
    /// this no deck would ever count as covering the frame.
    pub fn is_neutral_framing(&self, modulation: &crate::modulation::ModulationEngine) -> bool {
        use crate::params::ParamValue;
        self.is_static_framing(modulation)
            && self.params.param_order.iter().all(|name| {
                let default = self
                    .params
                    .definitions
                    .get(name)
                    .and_then(|d| d.default.as_ref());
                match (self.params.values.get(name), default) {
                    (Some(ParamValue::Float(value)), Some(default)) => default
                        .as_f64()
                        .is_some_and(|d| (f64::from(*value) - d).abs() < 1e-6),
                    // Transform's "Separate X / Y scale" switch, the crop's
                    // Border.
                    (Some(ParamValue::Bool(value)), Some(default)) => {
                        default.as_bool() == Some(*value)
                    }
                    // The border's colour: every crop has one.
                    (Some(ParamValue::Color(value)), Some(default)) => {
                        default.as_array().is_some_and(|d| {
                            d.len() == value.len()
                                && d.iter().zip(value).all(|(d, v)| {
                                    d.as_f64().is_some_and(|d| (d - f64::from(*v)).abs() < 1e-6)
                                })
                        })
                    }
                    _ => false,
                }
            })
    }

    /// A float setting as it stands, unmodulated.
    fn float(&self, name: &str) -> Option<f32> {
        match self.params.values.get(name)? {
            crate::params::ParamValue::Float(v) => Some(*v),
            _ => None,
        }
    }

    /// Whether the crop's border is a circle: not, for a crop saved before
    /// there was one; `None` for a value that is not a switch, which no
    /// sum here can take for either.
    fn circle(&self) -> Option<bool> {
        match self.params.values.get("border_circle") {
            None => Some(false),
            Some(crate::params::ParamValue::Bool(v)) => Some(*v),
            Some(_) => None,
        }
    }

    /// Whether this is a layer's own mask as Nida comes with it: the
    /// effect that cuts the layer out where its mask is — the picture it
    /// is given, see-through, its colour kept (`shaders/cutout.fs`). A
    /// show's or a user's own shader of that name is used in its place
    /// (see the shader registry) and may do anything: it is run as it is
    /// written.
    pub(crate) fn cuts_out(&self) -> bool {
        self.bundled_cutout
    }

    /// What is asked of the picture an effect is given, each frame it
    /// draws: a reading of it copied out, a copy of it kept for the
    /// settings window.
    fn copy_what_it_is_given(
        &mut self,
        context: &GpuContext,
        input_view: &wgpu::TextureView,
        cmd_buffers: &mut Vec<wgpu::CommandBuffer>,
    ) {
        // A reading of what the effect is given, asked for: copied out now.
        if let Some(probe) = self.screen_probe.as_mut() {
            probe.copy_from(context, input_view.texture(), cmd_buffers);
        }

        // A copy of what the effect is given, kept while asked for (see
        // `given_till`): for the settings window to show in the layer's
        // place. The effect itself runs as ever — nothing an output reads
        // is touched.
        if let Some(till) = self.given_till {
            if std::time::Instant::now() >= till {
                self.given_till = None;
                self.given = None;
            } else {
                self.copy_given(context, input_view, cmd_buffers);
            }
        }
    }

    /// A layer's own mask with no shape: it does nothing, rather than hide
    /// the whole layer.
    pub(crate) fn is_idle_layer_mask(&self) -> bool {
        self.mask.is_none() && self.shader.name() == crate::engine::value::mask::LAYER_MASK_EFFECT
    }

    /// Run on a clear frame it leaves it clear: a layer's mask with no
    /// shape, which does nothing, or a crop or Transform that only places
    /// the picture (`is_static_framing`) — but a crop with its border on,
    /// which draws the border whatever is in the frame.
    pub(crate) fn keeps_clear(&self, modulation: &crate::modulation::ModulationEngine) -> bool {
        if self.is_idle_layer_mask() {
            return true;
        }
        let bordered = self.shader.name() == "crop" && self.switch("border_mode") != Some(false);
        self.is_static_framing(modulation) && !bordered
    }

    fn switch(&self, name: &str) -> Option<bool> {
        match self.params.values.get(name)? {
            crate::params::ParamValue::Bool(v) => Some(*v),
            _ => None,
        }
    }

    /// How this Transform places the layer's picture — as it is set,
    /// whatever modulates it (a mask on the picture goes where the layer is
    /// set to be, not with every beat of a modulation on top). `None` for
    /// anything but Nida's own Transform, switched on, with numbers that
    /// are numbers.
    ///
    /// One that repeats or mirrors the picture across the frame places the
    /// whole pattern as it places the one picture, and a mask goes with the
    /// pattern (it is not itself repeated). One that is itself masked (over
    /// the API only) moves part of the frame: a mask after it goes with the
    /// part that moves. Left out, either made every mask on the layer jump
    /// the moment the mode was switched.
    pub(crate) fn places(&self) -> Option<crate::engine::value::mask::Placement> {
        if !self.bundled_transform || !self.enabled {
            return None;
        }
        let scale = self.float("scale")?;
        let scale = if self.switch("scale_mode")? {
            [scale * self.float("scale_x")?, scale * self.float("scale_y")?]
        } else {
            [scale, scale]
        };
        // (Looked at before a scale of nothing is made the least there is,
        // as the shader makes it: what is no number stays none.)
        if !scale.iter().all(|s| s.is_finite()) {
            return None;
        }
        let placement = crate::engine::value::mask::Placement {
            pos: [self.float("pos_x")?, self.float("pos_y")?],
            scale: scale.map(|s| s.max(1e-4)),
            rotation: self.float("rotation")?,
            flip: self.flips(),
        };
        placement.is_sound().then_some(placement)
    }

    /// Whether Transform mirrors the picture, left for right and top for
    /// bottom. One saved before there was a flip has none.
    pub(crate) fn flips(&self) -> [bool; 2] {
        let on = |name| {
            matches!(
                self.params.values.get(name),
                Some(crate::params::ParamValue::Bool(true))
            )
        };
        [on("flip_x"), on("flip_y")]
    }

    /// Transform's settings, when it is one and nothing modulates it:
    /// position, scale per axis, rotation, and whether it wraps.
    fn placement(
        &self,
        modulation: &crate::modulation::ModulationEngine,
    ) -> Option<([f32; 2], [f32; 2], f32, bool)> {
        if !self.bundled_transform || self.is_modulated(modulation) {
            return None;
        }
        let scale = self.float("scale")?;
        let scale = if self.switch("scale_mode")? {
            [
                scale * self.float("scale_x")?,
                scale * self.float("scale_y")?,
            ]
        } else {
            [scale, scale]
        };
        Some((
            [self.float("pos_x")?, self.float("pos_y")?],
            scale.map(|s| s.max(1e-4)),
            self.float("rotation")?,
            self.float("wrap")?.round() != 0.0,
        ))
    }

    /// A transform that only moves and scales — not turned, not wrapped, not
    /// masked or modulated: where the picture's centre goes (offset from the
    /// frame's, in frame units) and its scale. Such a move can be done by the
    /// pass that draws the picture (see `Deck::folded_placement`).
    pub(crate) fn plain_placement(
        &self,
        modulation: &crate::modulation::ModulationEngine,
    ) -> Option<([f32; 2], [f32; 2])> {
        if self.mask.is_some() {
            return None;
        }
        let (pos, scale, rotation, wraps) = self.placement(modulation)?;
        (rotation.abs() < 1e-6 && !wraps).then_some((pos, scale))
    }

    /// A crop not inverted, masked or modulated, as the pass that draws the
    /// picture can do it (see `Deck::fold`).
    pub(crate) fn plain_crop(
        &self,
        modulation: &crate::modulation::ModulationEngine,
    ) -> Option<crate::renderer::placed_picture::Crop> {
        if !self.bundled_crop || self.is_modulated(modulation) || self.mask.is_some() {
            return None;
        }
        if self.float("invert_crop")? > 0.5 {
            return None;
        }
        let border = if self.switch("border_mode")? {
            let color = match self.params.values.get("border_color")? {
                crate::params::ParamValue::Color(c) => *c,
                _ => return None,
            };
            Some(crate::renderer::placed_picture::Border {
                color,
                width: self.float("border_width")?,
                radius: self.float("border_radius")?,
                circle: if self.circle()? { 1.0 } else { 0.0 },
                strength: 1.0,
            })
        } else {
            None
        };
        Some(crate::renderer::placed_picture::Crop {
            left: self.float("crop_left")?,
            right: self.float("crop_right")?,
            bottom: self.float("crop_bottom")?,
            top: self.float("crop_top")?,
            feather: self.float("feather")?,
            border,
            strength: 1.0,
        })
    }

    /// Where a picture opaque in `area` (UV) is still certain to be opaque
    /// after this effect, on a frame `aspect` wide per unit high: cut down by
    /// crop, moved and scaled by transform. `None` for anything else, or
    /// framing that is modulated, inverted, rotated or wrapped.
    ///
    /// `fringe` is how many texels an edge may be soft by — crop
    /// anti-aliases its edges, and transform resamples them.
    pub(crate) fn opaque_after(
        &self,
        area: crate::renderer::region::Area,
        aspect: f32,
        modulation: &crate::modulation::ModulationEngine,
        fringe: &mut f32,
    ) -> Option<crate::renderer::region::Area> {
        use crate::renderer::region::Area;
        if self.mask.is_some() {
            return None;
        }
        if self.shader.name() == "crop" {
            if !self.bundled_crop || self.is_modulated(modulation) || self.float("invert_crop")? > 0.5 {
                return None;
            }
            // Past the feather, and inside the rounded corners. A circle's
            // is not worked out: nothing is hidden behind it.
            if self.switch("border_mode")? && self.circle()? {
                return None;
            }
            let feather = self.float("feather")?.max(0.0);
            let radius = if self.switch("border_mode")? {
                self.float("border_radius")?.max(0.0) / 1080.0
            } else {
                0.0
            };
            // Even an edge left at the frame's own is worked out per pixel,
            // and may leave the outermost pixels a hair short of opaque.
            // Top and Bottom measured up from the bottom; areas run down.
            let kept = Area {
                x0: self.float("crop_left")?,
                y0: 1.0 - self.float("crop_top")?,
                x1: self.float("crop_right")?,
                y1: 1.0 - self.float("crop_bottom")?,
            }
            .shrunk(feather + radius / aspect.max(1e-4), feather + radius);
            *fringe = fringe.max(1.0);
            return Some(area.intersect(&kept));
        }
        let (pos, scale, rotation, wraps) = self.placement(modulation)?;
        if wraps || rotation.abs() > 1e-6 {
            return None;
        }
        // The shader shows source point p at (p − ½)·scale + ½ + position —
        // its mirror, flipped — and nothing for a point off the source's
        // frame, whose edge is then an edge of the picture.
        let flip = self.flips();
        let mirrored = |v: f32, axis: usize| if flip[axis] { 1.0 - v } else { v };
        let place = |[x, y]: [f32; 2]| {
            [
                (mirrored(x, 0) - 0.5) * scale[0] + 0.5 + pos[0],
                (mirrored(y, 1) - 0.5) * scale[1] + 0.5 + pos[1],
            ]
        };
        let within = area.intersect(&Area::FRAME);
        // Nothing opaque stays nothing: an empty area's corners, mirrored,
        // would span what lies between them (a flipped crop keeping none).
        if within.is_empty() {
            return Some(within);
        }
        // A sample of the picture is solid only where the pixels it lies
        // between both are: an edge soft or clear in the picture reaches a
        // pixel of the PICTURE further in, which is as many pixels here as
        // the picture is drawn bigger. (One pixel here was allowed whatever
        // the scale: zoomed in five times, what lay under the picture's
        // soft edge was not drawn at all.)
        *fringe = (*fringe + 1.0) * scale[0].max(scale[1]) + 1.0;
        Some(Area::around(within.corners().map(place)))
    }

    /// The parts of its input this effect reads to put out `areas` (UV) —
    /// the same for a pointwise filter, moved back through a transform on
    /// a frame `aspect` wide per unit high, `size` in pixels, and as far
    /// round as its filter reaches (see [`transform_reach`]) — or `None`
    /// when it may read anywhere.
    pub(crate) fn input_needed(
        &self,
        areas: &[crate::renderer::region::Area],
        aspect: f32,
        size: (u32, u32),
        modulation: &crate::modulation::ModulationEngine,
    ) -> Option<Vec<crate::renderer::region::Area>> {
        use crate::renderer::region::Area;
        if self.pointwise && self.passes.iter().all(|p| p.target.is_none()) {
            // A mask mixes each pixel with the same one before: pointwise too.
            return Some(areas.to_vec());
        }
        if self.mask.is_some() {
            return None;
        }
        let (pos, scale, rotation, wraps) = self.placement(modulation)?;
        if wraps {
            return None;
        }
        // The shader's own steps back from an output point to its source.
        let (sin, cos) = (-rotation).sin_cos();
        let flip = self.flips();
        let mirrored = |v: f32, axis: usize| if flip[axis] { 1.0 - v } else { v };
        let back = |[x, y]: [f32; 2]| {
            let d = [(x - 0.5 - pos[0]) * aspect, y - 0.5 - pos[1]];
            let d = [d[0] * cos - d[1] * sin, d[0] * sin + d[1] * cos];
            [
                mirrored(d[0] / aspect / scale[0] + 0.5, 0),
                mirrored(d[1] / scale[1] + 0.5, 1),
            ]
        };
        let reach = transform_reach(scale);
        #[allow(clippy::cast_precision_loss)]
        let (dx, dy) = (reach / size.0.max(1) as f32, reach / size.1.max(1) as f32);
        Some(
            areas
                .iter()
                .filter(|area| !area.is_empty())
                .map(|area| {
                    Area::around(area.corners().map(back))
                        .shrunk(-dx, -dy)
                        .intersect(&Area::FRAME)
                })
                .filter(|area| !area.is_empty())
                .collect(),
        )
    }

    /// Set the UUID, used during scene restore to preserve identity.
    ///
    /// Rebuilds the modulation prefix in step. Assignments are stored as
    /// `fx_{uuid}:{param}`, so an effect that comes back under a different
    /// prefix than it was saved with loses every modulation routed at it.
    pub fn set_uuid(&mut self, uuid: String) {
        self.param_prefix = format!("fx_{uuid}");
        self.uuid = uuid;
    }

    /// Apply this effect to an input texture, outputting to target texture
    /// Optionally applies modulation to effect parameters using the given prefix
    ///
    /// # Errors
    ///
    /// Propagates any error from [`Effect::apply_with_modulation`], which is
    /// currently infallible.
    pub fn apply(
        &mut self,
        context: &GpuContext,
        input_view: &wgpu::TextureView,
        output_view: &wgpu::TextureView,
        uniforms: &ISFUniforms,
        cmd_buffers: &mut Vec<wgpu::CommandBuffer>,
    ) -> Result<()> {
        self.apply_with_modulation(
            context,
            input_view,
            output_view,
            uniforms,
            None,
            cmd_buffers,
        )
    }

    /// Apply this effect with modulation support
    ///
    /// # Errors
    ///
    /// Never fails today — recording the render passes is infallible. The
    /// `Result` is kept so callers stay source-compatible if a fallible step
    /// (pipeline recreation, pass-buffer reallocation) is added later.
    ///
    /// # Panics
    ///
    /// Panics if the user parameter buffer is absent immediately after
    /// `ensure_buffer` created it.
    pub fn apply_with_modulation(
        &mut self,
        context: &GpuContext,
        input_view: &wgpu::TextureView,
        output_view: &wgpu::TextureView,
        uniforms: &ISFUniforms,
        modulation: Option<&crate::modulation::ModulationEngine>,
        cmd_buffers: &mut Vec<wgpu::CommandBuffer>,
    ) -> Result<()> {
        self.apply_within(
            context,
            input_view,
            output_view,
            uniforms,
            modulation,
            cmd_buffers,
            None,
        )
    }

    /// [`Self::apply_with_modulation`], putting out only the parts `within`
    /// (scissor rectangles) and leaving the rest of `output_view` as it was
    /// — or all of it for `None`. A multi-pass effect still runs its own
    /// passes whole; only the last, into `output_view`, is limited.
    ///
    /// # Errors
    ///
    /// As [`Self::apply_with_modulation`].
    ///
    /// # Panics
    ///
    /// As [`Self::apply_with_modulation`].
    #[allow(clippy::too_many_arguments)]
    pub fn apply_within(
        &mut self,
        context: &GpuContext,
        input_view: &wgpu::TextureView,
        output_view: &wgpu::TextureView,
        uniforms: &ISFUniforms,
        modulation: Option<&crate::modulation::ModulationEngine>,
        cmd_buffers: &mut Vec<wgpu::CommandBuffer>,
        within: Option<&[crate::renderer::region::Pixels]>,
    ) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        // (Taken out while the effect draws and put back after: not copied,
        // frame after frame.)
        let Some(mask) = self.mask.take() else {
            self.apply_passes(
                context,
                input_view,
                output_view,
                uniforms,
                modulation,
                cmd_buffers,
                within,
            );
            return Ok(());
        };
        // Masked: the effect draws aside, and the mask mixes it in.
        let (width, height) = (
            uniforms.render_size[0].max(1.0) as u32,
            uniforms.render_size[1].max(1.0) as u32,
        );
        let mut pass = match self.mask_pass.take() {
            Some(pass) if pass.fits(self.target_format, width, height) => pass,
            _ => crate::renderer::mask::MaskPass::new(
                &context.device,
                self.target_format,
                width,
                height,
            ),
        };
        // A layer's own mask cuts the layer out: the mask's pass does that
        // of itself, with no pass of the `cutout` shader before it and no
        // texture for it to draw into.
        let cut = self.cuts_out();
        if cut {
            self.copy_what_it_is_given(context, input_view, cmd_buffers);
        } else {
            self.apply_passes(
                context,
                input_view,
                pass.scratch_view(&context.device),
                uniforms,
                modulation,
                cmd_buffers,
                within,
            );
        }
        // A mask on a layer is looked up where the layer's picture is now
        // (see `Deck::place_masks`); any other, where it says.
        let to_picture = self.mask_on;
        pass.draw(
            &context.device,
            &context.queue,
            cmd_buffers,
            &mask,
            &to_picture,
            cut,
            input_view,
            output_view,
            within,
        );
        self.mask_pass = Some(pass);
        self.mask = Some(mask);
        Ok(())
    }

    /// Whether this is one of Nida's frames with nothing moving it — no
    /// modulation, no mask — and how much of its layer's box its window
    /// then is: its Size, where the window keeps the box's shape; 1 where
    /// it is another shape, whose place no rectangle says better than the
    /// box itself. A frame sits round what its layer shows and leaves it
    /// where it was — what a Merge needs to know to move a framed layer
    /// (see `mixer::main_transition::layer_rect`), which it took for a layer
    /// that might be anywhere and only faded.
    ///
    /// One of Nida's: named frame_…, with the picture's copy among its
    /// passes (`CODED_INPUT`) and a Size and a Shape among its settings.
    pub(crate) fn frame_window(&self, modulation: &crate::modulation::ModulationEngine) -> Option<f32> {
        use crate::params::ParamValue;
        if !self.shader.name().starts_with("frame_")
            || !self.passes.iter().any(|pass| pass.coded_input == Some(true))
            || self.mask.is_some()
            || self.is_modulated(modulation)
        {
            return None;
        }
        let Some(ParamValue::Float(window)) = self.params.values.get("window") else {
            return None;
        };
        let Some(ParamValue::Long(shape)) = self.params.values.get("shape") else {
            return None;
        };
        Some(if *shape == 0 { window.clamp(0.0, 1.0) } else { 1.0 })
    }

    /// Whether a pass is wanted at the effect's settings: not, where every
    /// setting its `SKIPPED_AT` names has the value given there and nothing
    /// modulates one of them (it may be anywhere any frame). A pass that
    /// names none always is.
    fn pass_wanted(
        &self,
        pass_idx: usize,
        modulation: Option<&crate::modulation::ModulationEngine>,
    ) -> bool {
        use crate::params::ParamValue;
        let Some(plain) = self.passes[pass_idx].skipped_at.as_ref() else {
            return true;
        };
        let moved = |engine: &crate::modulation::ModulationEngine| {
            engine.assignments.iter().any(|(target, mods)| {
                !mods.is_empty()
                    && target
                        .strip_prefix(self.param_prefix.as_str())
                        .and_then(|rest| rest.strip_prefix(':'))
                        .is_some_and(|name| plain.contains_key(name))
            })
        };
        if modulation.is_some_and(moved) {
            return true;
        }
        plain.iter().any(|(name, at)| {
            let now = match self.params.values.get(name) {
                Some(ParamValue::Float(value)) => f64::from(*value),
                Some(ParamValue::Bool(value)) => f64::from(u8::from(*value)),
                Some(ParamValue::Long(value)) => f64::from(*value),
                // A setting it does not know: wanted, to be safe.
                _ => return true,
            };
            (now - at).abs() > 1e-6
        })
    }

    /// The effect's own passes, from `input_view` into `output_view`.
    #[allow(clippy::too_many_arguments)]
    fn apply_passes(
        &mut self,
        context: &GpuContext,
        input_view: &wgpu::TextureView,
        output_view: &wgpu::TextureView,
        uniforms: &ISFUniforms,
        modulation: Option<&crate::modulation::ModulationEngine>,
        cmd_buffers: &mut Vec<wgpu::CommandBuffer>,
        within: Option<&[crate::renderer::region::Pixels]>,
    ) {
        let load = if within.is_some() {
            wgpu::LoadOp::Load
        } else {
            wgpu::LoadOp::Clear(wgpu::Color::BLACK)
        };
        if !self.enabled {
            return;
        }
        self.copy_what_it_is_given(context, input_view, cmd_buffers);

        // Ensure user params buffer exists and update it (with modulation if available)
        self.params.ensure_buffer(&context.device);
        if let Some(mod_engine) = modulation {
            self.params.update_buffer_with_modulation(
                &context.queue,
                mod_engine,
                Some(&self.param_prefix),
            );
        } else {
            self.params.update_buffer(&context.queue);
        }
        let user_params_buffer = self
            .params
            .buffer()
            .expect("Buffer should exist after ensure_buffer");

        let imported_views: Vec<&wgpu::TextureView> =
            self.imported_textures.iter().map(|(_, _, v)| v).collect();
        let preprocessor_views: Vec<&wgpu::TextureView> = self
            .preprocessor_textures
            .iter()
            .map(|pp| &pp.view)
            .collect();

        let has_targeted_passes = self.passes.iter().any(|p| p.target.is_some());

        if has_targeted_passes {
            // Multi-pass effect: run targeted passes first, then final pass to output
            for pass_idx in 0..self.passes.len() {
                let pass = &self.passes[pass_idx];

                let target_name = match &pass.target {
                    Some(name) => name.clone(),
                    None => continue, // Final pass handled below
                };

                if pass.coded_input == Some(true) {
                    // Not the shader's to draw: the input as code values.
                    let wanted =
                        self.coded_input && self.on_layer && self.pass_wanted(pass_idx, modulation);
                    let in_turn = self.pass_uniform_buffers.get(pass_idx).is_some();
                    if let Some(buffer) = self.pass_buffers.get_mut(&target_name) {
                        copy_input_as_coded(
                            context,
                            input_view,
                            buffer,
                            &mut self.coded_copy,
                            self.target_format,
                            wanted,
                            in_turn,
                            cmd_buffers,
                        );
                    }
                    continue;
                }

                let iterations = 1;

                for _iter in 0..iterations {
                    let mut pass_uniforms = *uniforms;
                    pass_uniforms.pass_index = i32::try_from(pass_idx).unwrap_or(i32::MAX);
                    // Drawn in its turn, a pass has its uniforms in a buffer
                    // of its own (see below).
                    let own_uniforms = self.pass_uniform_buffers.get(pass_idx);
                    match own_uniforms {
                        Some(buffer) => context.queue.write_buffer(
                            buffer,
                            0,
                            bytemuck::cast_slice(&[pass_uniforms]),
                        ),
                        None => self
                            .pipeline
                            .update_uniforms(&context.queue, &pass_uniforms),
                    }

                    let pass_buffer_views: Vec<&wgpu::TextureView> = self
                        .passes
                        .iter()
                        .filter_map(|p| p.target.as_ref().and_then(|t| self.pass_buffers.get(t)))
                        .map(super::PassBuffer::read_view)
                        .collect();

                    let bind_group = self.pipeline.create_bind_group_with_uniforms(
                        &context.device,
                        own_uniforms.unwrap_or(&self.pipeline.uniform_buffer),
                        Some(input_view),
                        &pass_buffer_views,
                        &imported_views,
                        &preprocessor_views,
                        Some(user_params_buffer),
                    );

                    let target_view = self
                        .pass_buffers
                        .get(&target_name)
                        .map_or(output_view, super::PassBuffer::write_view);

                    let mut encoder =
                        context
                            .device
                            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                label: Some(&format!("Effect Pass {pass_idx} Encoder")),
                            });

                    {
                        let mut render_pass =
                            encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                                label: Some(&format!("Effect Pass {pass_idx} Render")),
                                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                    view: target_view,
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

                        render_pass.set_pipeline(&self.pipeline.pipeline);
                        render_pass.set_bind_group(0, &bind_group, &[]);
                        render_pass.draw(0..3, 0..1);
                    }

                    if own_uniforms.is_some() {
                        // In its turn, after what was drawn before it this
                        // frame — the picture it reads. Submitted at once
                        // (as below) it would run before that: it would read
                        // the input as the frame before left it, which, the
                        // deck's two textures taking turns, is the picture
                        // of the effect after this one.
                        cmd_buffers.push(encoder.finish());
                    } else {
                        // With the pipeline's one uniform buffer, a pass MUST
                        // be submitted at once — update_uniforms() overwrites
                        // that buffer each iteration, so batching would cause
                        // all passes to see the last pass's data. A filter
                        // with a target kept from frame to frame is left so,
                        // reading its input as the frame before left it.
                        context.submit(std::iter::once(encoder.finish()));
                    }

                    if let Some(pb) = self.pass_buffers.get_mut(&target_name) {
                        pb.swap();
                    }
                }
            }

            // Final pass: render to output_view using pass buffer results + input
            let mut final_uniforms = *uniforms;
            final_uniforms.pass_index = i32::try_from(self.passes.len()).unwrap_or(i32::MAX);
            self.pipeline
                .update_uniforms(&context.queue, &final_uniforms);

            let pass_buffer_views: Vec<&wgpu::TextureView> = self
                .passes
                .iter()
                .filter_map(|p| p.target.as_ref().and_then(|t| self.pass_buffers.get(t)))
                .map(super::PassBuffer::read_view)
                .collect();

            let bind_group = self.pipeline.create_bind_group(
                &context.device,
                Some(input_view),
                &pass_buffer_views,
                &imported_views,
                &preprocessor_views,
                Some(user_params_buffer),
            );

            let mut encoder =
                context
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("Effect Final Pass Encoder"),
                    });

            {
                let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("Effect Final Pass Render"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: output_view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load,
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });

                render_pass.set_pipeline(&self.pipeline.pipeline);
                render_pass.set_bind_group(0, &bind_group, &[]);
                crate::renderer::region::draw_within(&mut render_pass, within);
            }

            cmd_buffers.push(encoder.finish());
        } else {
            // Simple single-pass effect
            self.pipeline.update_uniforms(&context.queue, uniforms);

            let bind_group = self.pipeline.create_bind_group(
                &context.device,
                Some(input_view),
                &[],
                &imported_views,
                &preprocessor_views,
                Some(user_params_buffer),
            );

            let mut encoder =
                context
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("Effect Render Encoder"),
                    });

            {
                let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("Effect Render Pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: output_view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load,
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });

                render_pass.set_pipeline(&self.pipeline.pipeline);
                render_pass.set_bind_group(0, &bind_group, &[]);
                crate::renderer::region::draw_within(&mut render_pass, within);
            }

            cmd_buffers.push(encoder.finish());
        }
    }
}

/// A `CODED_INPUT` target (`buffer`): the effect's input as its code values
/// (sRGB), each colour weighted by how solid it is, the input's own size —
/// for the shader to filter with the GPU's own samples where it draws the
/// picture at another size than it is (a frame, its picture fitted inside
/// it). A shader's own pass could not make it: an effect's pass targets are
/// 1920×1080's measure whatever the layer's size, two textures each, and
/// drawn whether wanted or not.
///
/// The input is a layer's picture among its effects: its colour NOT
/// weighted by how solid it is (the copy weights it; the shader un-weights
/// what its filter comes to).
///
/// One texture: made when first `wanted` and whenever the input's size
/// changes, and let go while it is not — a single clear texel in its place,
/// by which the shader knows there is none. `copy` draws it (taken with
/// the effect; here if there was none then). `in_turn`: it is drawn in its
/// turn among this frame's draws (see `Effect::apply_passes`), after the
/// stage whose picture it reads.
#[allow(clippy::too_many_arguments)]
fn copy_input_as_coded(
    context: &GpuContext,
    input_view: &wgpu::TextureView,
    buffer: &mut super::PassBuffer,
    copy: &mut Option<crate::renderer::context::LayerCopy>,
    format: wgpu::TextureFormat,
    wanted: bool,
    in_turn: bool,
    cmd_buffers: &mut Vec<wgpu::CommandBuffer>,
) {
    // What draws the copy, before the target is made its size: could it not
    // be had (it always can, today), the target stays the single texel and
    // the shader takes one sample — not a copy the input's size with
    // nothing drawn in it.
    if wanted && copy.is_none() {
        *copy = context.layer_copy(format);
    }
    let copy = if wanted {
        copy.as_ref().and_then(|copy| copy.lock().ok())
    } else {
        None
    };
    let source = input_view.texture();
    let size = if copy.is_some() {
        (source.width(), source.height())
    } else {
        (1, 1)
    };
    if (buffer.texture_a.width(), buffer.texture_a.height()) != size {
        let texture = context.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Effect Input As Coded"),
            size: wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        buffer.view_a = texture.create_view(&wgpu::TextureViewDescriptor::default());
        buffer.texture_a = texture;
        buffer.read_idx = 0;
    }
    let Some(copy) = copy else {
        return;
    };
    let bind = copy.create_bind_group(&context.device, input_view);
    let mut encoder = context
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("Effect Input As Coded Encoder"),
        });
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("Effect Input As Coded"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &buffer.view_a,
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
        copy.render(&mut pass, &bind);
    }
    if in_turn {
        cmd_buffers.push(encoder.finish());
    } else {
        context.submit(std::iter::once(encoder.finish()));
    }
}

/// The Transform Nida comes with.
const TRANSFORM: &str = include_str!("../../../shaders/transform.fs");

/// Whether `shader` is that Transform: named so, its lines those very
/// lines, and its header that header — every setting, default and range.
/// A workspace's or a user's shader of the same name is used in its place
/// (see the shader registry), and may do anything; or the same from other
/// defaults, and "at rest" is said of a shader at its defaults.
fn is_bundled_transform(shader: &crate::isf::ISFShader) -> bool {
    shader.name() == "transform" && same_shader(shader, TRANSFORM)
}

/// Whether `shader` is, lines and header, the shader the file `ours` holds.
fn same_shader(shader: &crate::isf::ISFShader, ours: &str) -> bool {
    let Ok(ours) = crate::isf::ISFShader::from_string(ours) else {
        return false;
    };
    let header = |shader: &crate::isf::ISFShader| serde_json::to_value(&shader.metadata).ok();
    match (header(&ours), header(shader)) {
        (Some(a), Some(b)) => a == b && ours.fragment_source == shader.fragment_source,
        _ => false,
    }
}

/// The `cutout` Nida comes with: a layer's own mask.
const CUTOUT: &str = include_str!("../../../shaders/cutout.fs");

/// Whether `shader` is that `cutout`, as `is_bundled_transform` for
/// Transform.
fn is_bundled_cutout(shader: &crate::isf::ISFShader) -> bool {
    shader.name() == crate::engine::value::mask::LAYER_MASK_EFFECT && same_shader(shader, CUTOUT)
}

/// The Crop Nida comes with.
const CROP: &str = include_str!("../../../shaders/crop.fs");

/// Whether `shader` is that Crop, as `is_bundled_transform` for Transform.
fn is_bundled_crop(shader: &crate::isf::ISFShader) -> bool {
    shader.name() == "crop" && same_shader(shader, CROP)
}

/// How many of its input's pixels round a point a Transform reads to draw
/// the picture at `scale`, by the placing pass's filter (see
/// `scaled_sample.wgsl`): its bicubic's — two and a half each way — or,
/// drawn smaller, half the pixels the one drawn covers and one more (four
/// samples each way at most, each standing for its share of them). One
/// bilinear sample reached a pixel, which the margin every part is drawn
/// with covered; a part drawn from too little of its input held what the
/// frame before left there.
pub(crate) fn transform_reach(scale: [f32; 2]) -> f32 {
    let covers = 1.0 / scale[0].min(scale[1]).max(1e-4);
    (covers / 2.0 + 1.0).max(2.5)
}

impl PassBuffer {
    /// Get the current read texture view
    pub fn read_view(&self) -> &wgpu::TextureView {
        if self.read_idx == 0 {
            &self.view_a
        } else {
            self.view_b.as_ref().unwrap_or(&self.view_a)
        }
    }

    /// Get the current write texture view — always the one not being read.
    pub fn write_view(&self) -> &wgpu::TextureView {
        if self.read_idx == 0 {
            self.view_b.as_ref().unwrap_or(&self.view_a)
        } else {
            &self.view_a
        }
    }

    /// Swap read/write buffers. Call after rendering the pass that targets this
    /// buffer, so later passes (and the next frame) read what was just written.
    ///
    /// Unconditional, including for non-persistent buffers: the read and write
    /// views must never be the same texture, or the pass that targets it binds
    /// it as both a colour attachment and a sampled resource. `persistent` now
    /// governs only whether the contents carry meaning across frames — which is
    /// what the ISF key actually means — not the buffering strategy.
    pub fn swap(&mut self) {
        self.read_idx = 1 - self.read_idx;
    }
}

#[cfg(test)]
mod reach_tests {
    use super::transform_reach;
    use crate::renderer::region::Area;

    /// To put out a part of its picture a Transform reads that part of its
    /// input taken back through its place and scale — and as far round it
    /// as its filter reaches (`transform_reach`, in pixels of the layer),
    /// each way, no further than the frame's edge. Nothing is read for a
    /// part of no size. (No picture tells whether the reach is there: each
    /// part is drawn with a margin of two pixels, read in its turn, and
    /// what that takes of the input covers a Transform's filter at every
    /// scale. This is the reckoning itself.)
    #[test]
    fn a_transform_reads_round_the_part_it_puts_out() {
        let Ok(ctx) = crate::renderer::GpuContext::new_headless() else {
            return;
        };
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("shaders/transform.fs");
        let shader = crate::isf::ISFShader::from_file(path).expect("the shader");
        let mut transform = crate::deck::Effect::new(&ctx, shader).expect("an effect");
        let modulation = crate::modulation::ModulationEngine::new();
        let (wide, high) = (640_u32, 360_u32);
        let aspect = wide as f32 / high as f32;
        let near = |got: &Area, want: [f32; 4]| {
            [got.x0, got.y0, got.x1, got.y1]
                .iter()
                .zip(&want)
                .all(|(g, w)| (g - w).abs() < 1e-5)
        };
        // At half its size in the bottom-right quarter: the part from 0.6
        // to 0.8 of the frame is the picture's 0.2 to 0.6, and two and a
        // half pixels more each way.
        transform.params.set_float("scale", 0.5);
        transform.params.set_float("pos_x", 0.25);
        transform.params.set_float("pos_y", 0.25);
        let part = Area {
            x0: 0.6,
            y0: 0.6,
            x1: 0.8,
            y1: 0.8,
        };
        let needed = transform
            .input_needed(&[part], aspect, (wide, high), &modulation)
            .expect("a Transform that moves and scales");
        let (dx, dy) = (2.5 / wide as f32, 2.5 / high as f32);
        assert_eq!(needed.len(), 1);
        assert!(near(&needed[0], [0.2 - dx, 0.2 - dy, 0.6 + dx, 0.6 + dy]), "{:?}", needed[0]);
        // At a tenth of its size its filter reaches six pixels: the part
        // from 0.74 to 0.76 is the picture's 0.4 to 0.6.
        transform.params.set_float("scale", 0.1);
        let part = Area {
            x0: 0.74,
            y0: 0.74,
            x1: 0.76,
            y1: 0.76,
        };
        let needed = transform
            .input_needed(&[part], aspect, (wide, high), &modulation)
            .expect("a Transform that moves and scales");
        let (dx, dy) = (6.0 / wide as f32, 6.0 / high as f32);
        assert!(near(&needed[0], [0.4 - dx, 0.4 - dy, 0.6 + dx, 0.6 + dy]), "{:?}", needed[0]);
        // No further than the frame's edge; and nothing for a part of no size.
        let all = transform
            .input_needed(&[Area::FRAME], aspect, (wide, high), &modulation)
            .expect("a Transform that moves and scales");
        assert!(near(&all[0], [0.0, 0.0, 1.0, 1.0]), "{:?}", all[0]);
        let none = Area {
            x0: 0.5,
            y0: 0.5,
            x1: 0.5,
            y1: 0.7,
        };
        let needed = transform
            .input_needed(&[none], aspect, (wide, high), &modulation)
            .expect("a Transform that moves and scales");
        assert!(needed.is_empty(), "{needed:?}");
    }

    /// At its own size and bigger a Transform reads its bicubic's two and a
    /// half pixels round a point; drawn smaller, half of what a pixel
    /// covers and one — by the smaller of its two scales.
    #[test]
    fn transform_reads_as_far_as_its_filter_reaches() {
        assert!((transform_reach([1.0, 1.0]) - 2.5).abs() < 1e-6);
        assert!((transform_reach([2.0, 2.0]) - 2.5).abs() < 1e-6);
        assert!((transform_reach([0.5, 0.5]) - 2.5).abs() < 1e-6);
        assert!((transform_reach([0.25, 0.25]) - 3.0).abs() < 1e-6);
        assert!((transform_reach([0.1, 0.1]) - 6.0).abs() < 1e-4);
        assert!((transform_reach([1.0, 0.125]) - 5.0).abs() < 1e-5);
        assert!(transform_reach([0.0, 1.0]).is_finite());
    }
}

#[cfg(test)]
mod cutout_tests {
    /// A layer's own mask is cut by the mask's pass alone only when its
    /// shader is the `cutout` Nida comes with: a show's own shader of that
    /// name — which the registry uses in its place — is run as written.
    #[test]
    fn only_nidas_own_cutout_is_cut_by_the_masks_pass() {
        let Ok(ctx) = crate::renderer::GpuContext::new_headless() else {
            return;
        };
        let ours = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("shaders/cutout.fs");
        let shader = crate::isf::ISFShader::from_file(&ours).expect("the shader");
        assert!(crate::deck::Effect::new(&ctx, shader).expect("an effect").cuts_out());

        let folder = tempfile::tempdir().expect("a folder");
        let theirs = folder.path().join("cutout.fs");
        let text = std::fs::read_to_string(&ours).expect("its text");
        let kept = text.replace("vec4(src.rgb, 0.0)", "src");
        assert_ne!(kept, text, "the line that cuts");
        std::fs::write(&theirs, kept).expect("written");
        let shader = crate::isf::ISFShader::from_file(&theirs).expect("the shader");
        assert_eq!(shader.name(), crate::engine::value::mask::LAYER_MASK_EFFECT);
        assert!(
            !crate::deck::Effect::new(&ctx, shader).expect("an effect").cuts_out(),
            "another shader under the name: run as it is written"
        );

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("shaders/transform.fs");
        let shader = crate::isf::ISFShader::from_file(path).expect("the shader");
        assert!(!crate::deck::Effect::new(&ctx, shader).expect("an effect").cuts_out());
    }
}
