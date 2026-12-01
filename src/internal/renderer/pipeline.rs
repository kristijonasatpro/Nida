use anyhow::Result;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use wgpu::util::DeviceExt;

/// ISF shader uniforms (automatic variables)
/// Layout is 16-byte aligned for GPU compatibility
#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct ISFUniforms {
    pub time: f32,
    pub time_delta: f32,
    pub frame_index: u32,
    pub pass_index: i32, // PASSINDEX for multi-pass rendering
    pub render_size: [f32; 2],
    // Audio uniforms
    pub audio_level: f32,      // Overall audio level (0.0 to 1.0)
    pub audio_bass: f32,       // Low frequency level
    pub audio_mid: f32,        // Mid frequency level
    pub audio_treble: f32,     // High frequency level
    pub audio_bpm: f32,        // Detected BPM (0.0 if not detected)
    pub audio_beat_phase: f32, // Phase within beat cycle (0.0 to 1.0)
    pub date: [f32; 4],
    /// Engine-side phase accumulators (accumulated dt * param * scale per frame)
    pub phase_times: [f32; 4],
}

impl Default for ISFUniforms {
    fn default() -> Self {
        Self {
            time: 0.0,
            time_delta: 0.0,
            frame_index: 0,
            pass_index: 0,
            render_size: [800.0, 600.0],
            audio_level: 0.0,
            audio_bass: 0.0,
            audio_mid: 0.0,
            audio_treble: 0.0,
            audio_bpm: 0.0,
            audio_beat_phase: 0.0,
            date: [2026.0, 2.0, 27.0, 0.0],
            phase_times: [0.0; 4],
        }
    }
}

/// Unified shader pipeline — handles generators, filters, single-pass, and multi-pass shaders.
///
/// Binding layout adapts to shader needs:
///   Simple generator:   [0: Uniforms, 1: `UserParams`]
///   Simple filter:      [0: Uniforms, 1: Sampler, 2: inputImage, 3: `UserParams`]
///   Multi-pass gen:     [0: Uniforms, 1: Sampler, 2..N: passBuffers, N+1..M: imported, M+1..P: preprocessor, P+1: `UserParams`]
///   Multi-pass filter:  [0: Uniforms, 1: Sampler, 2: inputImage, 3..N: passBuffers, N+1..M: imported, M+1..P: preprocessor, P+1: `UserParams`]
///   With imported:      [0: Uniforms, 1: Sampler, ..., N+1..M: imported, M+1..P: preprocessor, P+1: `UserParams`]
pub struct UnifiedPipeline {
    /// Pipeline for the color-path format. Every render target this pipeline
    /// draws into — final target and pass buffers alike — is
    /// `COLOR_PATH_FORMAT`, so one pipeline covers all of them.
    pub pipeline: wgpu::RenderPipeline,
    pub bind_group_layout: wgpu::BindGroupLayout,
    pub uniform_buffer: wgpu::Buffer,
    /// Sampler — present when shader has textures (input image, pass buffers, or imported)
    pub sampler: Option<wgpu::Sampler>,
    /// Whether this shader has an input image binding (i.e. it's a filter)
    pub has_input_image: bool,
    /// Number of pass buffer texture bindings
    pub num_pass_buffers: usize,
    /// Number of imported texture bindings
    pub num_imported_textures: usize,
    /// Number of preprocessor texture bindings
    pub num_preprocessor_textures: usize,
    /// Default user params buffer (256 bytes of zeros)
    pub default_user_params_buffer: wgpu::Buffer,
    /// The binding index where user params live
    pub user_params_binding: u32,
    /// The primary format this pipeline was created for
    pub surface_format: wgpu::TextureFormat,
}

/// What of a shader's pipeline is the same wherever the shader is used:
/// what the GPU compiles. Making it is what adding an effect or an input
/// costs — tens of milliseconds on the thread that asked, the show waiting
/// when that is the show's.
#[derive(Clone)]
struct Compiled {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    /// The binding index where user params live
    user_params_binding: u32,
}

/// What a pipeline is compiled from: of the same, the same pipeline.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Recipe {
    spirv: Arc<[u32]>,
    format: wgpu::TextureFormat,
    has_input_image: bool,
    pass_buffers: usize,
    imported_textures: usize,
    preprocessor_textures: usize,
}

/// The pipelines compiled so far on a device, kept to be used again (see
/// [`UnifiedPipeline::kept`]). Crop and Transform are on every layer, and a
/// frame or an effect is on many: each is compiled the first time it is
/// used, and every use after that takes the pipeline from here — its own
/// buffers and bind groups, which are what differs between two uses, made
/// for it as before.
#[derive(Default)]
pub struct CompiledPipelines {
    kept: Mutex<HashMap<Recipe, Compiled>>,
    compiled: AtomicUsize,
}

/// More kept than any show's shaders come to — a shader edited over and
/// over while Nida runs: begun again, rather than grown without end.
const MOST_KEPT: usize = 1024;

/// Compiling ahead stops at this many kept: the rest of the room is the
/// show's, and what was compiled ahead is not let go of to make it.
const MOST_AHEAD: usize = MOST_KEPT / 2;

impl CompiledPipelines {
    /// How many pipelines have been compiled: not found here, and made.
    pub fn compiled(&self) -> usize {
        self.compiled.load(Ordering::Relaxed)
    }

    /// Keep `compiled` for `recipe`, compiled ahead — when there is still
    /// room to compile ahead in, and no other has kept one for the recipe
    /// meanwhile: nothing kept is let go of for it, as [`Self::keep`] lets
    /// go of all when the show's own use fills the room. Says whether it
    /// was kept.
    fn keep_ahead(&self, recipe: Recipe, compiled: Compiled) -> bool {
        let not_kept = {
            let mut kept = self.kept();
            if kept.len() < MOST_AHEAD && !kept.contains_key(&recipe) {
                kept.insert(recipe, compiled);
                None
            } else {
                Some(compiled)
            }
        };
        // Given back to the GPU once the lock is let go of.
        not_kept.is_none()
    }

    /// Whether one more may be compiled ahead (see
    /// [`UnifiedPipeline::compile_ahead`]).
    pub fn room_ahead(&self) -> bool {
        self.kept().len() < MOST_AHEAD
    }

    fn kept(&self) -> std::sync::MutexGuard<'_, HashMap<Recipe, Compiled>> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keep `compiled` for `recipe`. What that lets go of — all that was
    /// kept, when there is no room for one more; another's pipeline for
    /// the same recipe, compiled at the same moment — is let go of once
    /// the lock is: giving a pipeline back to the GPU is not held against
    /// a thread that only wants to take one.
    fn keep(&self, recipe: Recipe, compiled: Compiled) {
        let let_go = {
            let mut kept = self.kept();
            let all = if kept.len() >= MOST_KEPT && !kept.contains_key(&recipe) {
                std::mem::take(&mut *kept)
            } else {
                HashMap::new()
            };
            (all, kept.insert(recipe, compiled))
        };
        drop(let_go);
    }
}

impl Compiled {
    /// As [`Self::new`], and an error when the GPU would not have it. Its
    /// errors on this thread while the pipeline is made are taken here —
    /// wgpu's error scopes are each thread's own — rather than left to the
    /// device's handler: a pipeline that is none is never handed on to be
    /// drawn with, nor kept to be handed on again.
    // Pipeline construction takes many distinct GPU descriptors; no shared invariant to bundle.
    #[allow(clippy::too_many_arguments)]
    fn checked(
        device: &wgpu::Device,
        spirv: &[u32],
        surface_format: wgpu::TextureFormat,
        has_input_image: bool,
        num_pass_buffers: usize,
        num_imported_textures: usize,
        num_preprocessor_textures: usize,
    ) -> Result<Self> {
        let scopes = [
            wgpu::ErrorFilter::Validation,
            wgpu::ErrorFilter::OutOfMemory,
            wgpu::ErrorFilter::Internal,
        ]
        .map(|errors| device.push_error_scope(errors));
        let compiled = Self::new(
            device,
            spirv,
            surface_format,
            has_input_image,
            num_pass_buffers,
            num_imported_textures,
            num_preprocessor_textures,
        );
        let mut refused = None;
        // Popped in the reverse of the order they were pushed in.
        for scope in scopes.into_iter().rev() {
            if let Some(error) = pollster::block_on(scope.pop()) {
                refused.get_or_insert(error);
            }
        }
        let compiled = compiled?;
        match refused {
            Some(error) => Err(anyhow::anyhow!(
                "The GPU would not have the shader's pipeline: {error}"
            )),
            None => Ok(compiled),
        }
    }

    // Pipeline construction takes many distinct GPU descriptors; no shared invariant to bundle.
    #[allow(clippy::too_many_arguments)]
    fn new(
        device: &wgpu::Device,
        spirv: &[u32],
        surface_format: wgpu::TextureFormat,
        has_input_image: bool,
        num_pass_buffers: usize,
        num_imported_textures: usize,
        num_preprocessor_textures: usize,
    ) -> Result<Self> {
        // Convert SPIR-V to WGSL using naga
        let spirv_bytes: Vec<u8> = spirv.iter().flat_map(|word| word.to_le_bytes()).collect();

        let module =
            naga::front::spv::parse_u8_slice(&spirv_bytes, &naga::front::spv::Options::default())?;
        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)?;

        let wgsl =
            naga::back::wgsl::write_string(&module, &info, naga::back::wgsl::WriterFlags::empty())?;

        let shader_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("ISF Unified Shader Module"),
            source: wgpu::ShaderSource::Wgsl(wgsl.into()),
        });

        let has_textures = has_input_image
            || num_pass_buffers > 0
            || num_imported_textures > 0
            || num_preprocessor_textures > 0;

        // Build bind group layout entries dynamically
        let mut layout_entries = vec![];
        let mut next_binding: u32 = 0;

        // Binding 0: ISFUniforms (always present)
        layout_entries.push(wgpu::BindGroupLayoutEntry {
            binding: next_binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: std::num::NonZeroU64::new(
                    std::mem::size_of::<ISFUniforms>() as u64
                ),
            },
            count: None,
        });
        next_binding += 1;

        // Sampler (only if shader uses textures).
        //
        // Always filtering: Rgba16Float is a filterable format, so pass buffers no
        // longer force NonFiltering/Nearest on every input the way Rgba32Float did.
        // Multipass shaders keep bilinear filtering. See spec/unified-color-pipeline.md.
        if has_textures {
            layout_entries.push(wgpu::BindGroupLayoutEntry {
                binding: next_binding,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            });
            next_binding += 1;
        }

        // Input image texture (for filters).
        //
        // Filterable unconditionally: every texture this pipeline samples — input
        // image, pass buffers, imported images — is now COLOR_PATH_FORMAT
        // (Rgba16Float), which is a filterable format. This must stay in agreement
        // with the sampler above; wgpu rejects a filtering sampler paired with a
        // non-filterable texture at pipeline creation.
        if has_input_image {
            layout_entries.push(wgpu::BindGroupLayoutEntry {
                binding: next_binding,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            });
            next_binding += 1;
        }

        // Pass buffer textures
        for _ in 0..num_pass_buffers {
            layout_entries.push(wgpu::BindGroupLayoutEntry {
                binding: next_binding,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            });
            next_binding += 1;
        }

        // Imported image textures (ISF IMPORTED)
        for _ in 0..num_imported_textures {
            layout_entries.push(wgpu::BindGroupLayoutEntry {
                binding: next_binding,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            });
            next_binding += 1;
        }

        // Preprocessor texture bindings (after imported, before user params)
        for _ in 0..num_preprocessor_textures {
            layout_entries.push(wgpu::BindGroupLayoutEntry {
                binding: next_binding,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    multisampled: false,
                    view_dimension: wgpu::TextureViewDimension::D2,
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                },
                count: None,
            });
            next_binding += 1;
        }

        // User params (always last)
        let user_params_binding = next_binding;
        layout_entries.push(wgpu::BindGroupLayoutEntry {
            binding: user_params_binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("ISF Unified Bind Group Layout"),
            entries: &layout_entries,
        });

        // Pipeline layout
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("ISF Unified Pipeline Layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        let vertex_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Fullscreen Vertex Shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shaders/fullscreen.wgsl").into()),
        });

        // Helper to create a render pipeline for a specific format
        let create_pipeline = |format: wgpu::TextureFormat, label: &str| {
            // Rgba16Float is blendable, so there is no longer a format for which
            // blending must be disabled.
            let blend_state = Some(wgpu::BlendState::REPLACE);
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &vertex_shader,
                    entry_point: Some("vs_main"),
                    buffers: &[],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader_module,
                    entry_point: Some("main"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: blend_state,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                }),
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    strip_index_format: None,
                    front_face: wgpu::FrontFace::Ccw,
                    cull_mode: None,
                    polygon_mode: wgpu::PolygonMode::Fill,
                    unclipped_depth: false,
                    conservative: false,
                },
                depth_stencil: None,
                multisample: wgpu::MultisampleState {
                    count: 1,
                    mask: !0,
                    alpha_to_coverage_enabled: false,
                },
                multiview_mask: None,
                cache: None,
            })
        };

        let pipeline = create_pipeline(surface_format, "ISF Unified Render Pipeline");

        Ok(Self {
            pipeline,
            bind_group_layout,
            user_params_binding,
        })
    }
}

impl UnifiedPipeline {
    /// Create a unified pipeline from SPIR-V bytecode, compiled here and
    /// now. [`Self::kept`] is the one to use where a `GpuContext` is at
    /// hand: it compiles a shader once.
    ///
    /// - `has_input_image`: true for filters (binding for inputImage texture)
    /// - `num_pass_buffers`: number of persistent/pass buffer textures
    /// - `num_imported_textures`: number of ISF IMPORTED image textures
    /// - `num_preprocessor_textures`: number of preprocessor texture bindings
    /// - `surface_format`: target texture format — always `COLOR_PATH_FORMAT`
    ///
    /// # Errors
    ///
    /// Returns an error if the SPIR-V fails to parse, fails naga validation, or
    /// cannot be transpiled to WGSL — or if the GPU will not have the
    /// pipeline made of it.
    // Pipeline construction takes many distinct GPU descriptors; no shared invariant to bundle.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        device: &wgpu::Device,
        spirv: &[u32],
        surface_format: wgpu::TextureFormat,
        has_input_image: bool,
        num_pass_buffers: usize,
        num_imported_textures: usize,
        num_preprocessor_textures: usize,
    ) -> Result<Self> {
        let compiled = Compiled::checked(
            device,
            spirv,
            surface_format,
            has_input_image,
            num_pass_buffers,
            num_imported_textures,
            num_preprocessor_textures,
        )?;
        Ok(Self::of(
            device,
            compiled,
            surface_format,
            has_input_image,
            num_pass_buffers,
            num_imported_textures,
            num_preprocessor_textures,
        ))
    }

    /// As [`Self::new`], the compiled part taken from those kept for
    /// `context`'s device when this shader has been used on it before — for
    /// the same format, with as many textures of each kind — and compiled
    /// and kept when it has not. One the GPU would not have is an error,
    /// and not kept: the next use compiles it again.
    ///
    /// # Errors
    ///
    /// As [`Self::new`].
    // Pipeline construction takes many distinct GPU descriptors; no shared invariant to bundle.
    #[allow(clippy::too_many_arguments)]
    pub fn kept(
        context: &super::context::GpuContext,
        spirv: &[u32],
        surface_format: wgpu::TextureFormat,
        has_input_image: bool,
        num_pass_buffers: usize,
        num_imported_textures: usize,
        num_preprocessor_textures: usize,
    ) -> Result<Self> {
        let recipe = Recipe {
            spirv: spirv.into(),
            format: surface_format,
            has_input_image,
            pass_buffers: num_pass_buffers,
            imported_textures: num_imported_textures,
            preprocessor_textures: num_preprocessor_textures,
        };
        let pipelines = &context.pipelines;
        // Not held while compiling: two threads may compile the same shader
        // at once — a show's inputs are loaded on several — and either's
        // pipeline will do.
        let found = pipelines.kept().get(&recipe).cloned();
        let compiled = if let Some(compiled) = found {
            compiled
        } else {
            pipelines.compiled.fetch_add(1, Ordering::Relaxed);
            let compiled = Compiled::checked(
                &context.device,
                spirv,
                surface_format,
                has_input_image,
                num_pass_buffers,
                num_imported_textures,
                num_preprocessor_textures,
            )?;
            pipelines.keep(recipe, compiled.clone());
            compiled
        };
        Ok(Self::of(
            &context.device,
            compiled,
            surface_format,
            has_input_image,
            num_pass_buffers,
            num_imported_textures,
            num_preprocessor_textures,
        ))
    }

    /// Compile ahead what [`Self::kept`] will ask for with the same of
    /// everything, and keep it: the pipeline alone — no buffers, no
    /// sampler, nothing uploaded — so that the first use of the shader
    /// finds it there. For a thread that is not the show's (see
    /// `deck::warm`). Says whether it was compiled now: not, when it was
    /// there already, or there is no more room to compile ahead in.
    ///
    /// # Errors
    ///
    /// As [`Self::new`]: a pipeline the GPU will not have is an error here,
    /// taken on this thread, and not kept — nothing of it reaches what the
    /// show is drawing meanwhile.
    // Pipeline construction takes many distinct GPU descriptors; no shared invariant to bundle.
    #[allow(clippy::too_many_arguments)]
    pub fn compile_ahead(
        context: &super::context::GpuContext,
        spirv: &[u32],
        surface_format: wgpu::TextureFormat,
        has_input_image: bool,
        num_pass_buffers: usize,
        num_imported_textures: usize,
        num_preprocessor_textures: usize,
    ) -> Result<bool> {
        let recipe = Recipe {
            spirv: spirv.into(),
            format: surface_format,
            has_input_image,
            pass_buffers: num_pass_buffers,
            imported_textures: num_imported_textures,
            preprocessor_textures: num_preprocessor_textures,
        };
        let pipelines = &context.pipelines;
        if pipelines.kept().contains_key(&recipe) || !pipelines.room_ahead() {
            return Ok(false);
        }
        pipelines.compiled.fetch_add(1, Ordering::Relaxed);
        let compiled = Compiled::checked(
            &context.device,
            spirv,
            surface_format,
            has_input_image,
            num_pass_buffers,
            num_imported_textures,
            num_preprocessor_textures,
        )?;
        Ok(pipelines.keep_ahead(recipe, compiled))
    }

    /// A pipeline of `compiled` and what is one use's own: its uniforms,
    /// its sampler, its default user params.
    // The parts are distinct GPU resources; no shared invariant to bundle.
    #[allow(clippy::too_many_arguments)]
    fn of(
        device: &wgpu::Device,
        compiled: Compiled,
        surface_format: wgpu::TextureFormat,
        has_input_image: bool,
        num_pass_buffers: usize,
        num_imported_textures: usize,
        num_preprocessor_textures: usize,
    ) -> Self {
        // Create uniform buffer
        let uniforms = ISFUniforms::default();
        let uniform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("ISF Uniform Buffer"),
            contents: bytemuck::cast_slice(&[uniforms]),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let has_textures = has_input_image
            || num_pass_buffers > 0
            || num_imported_textures > 0
            || num_preprocessor_textures > 0;

        // Sampler — present when the shader has textures; filtering, as the
        // layout says (see `Compiled::new`).
        let sampler = has_textures.then(|| {
            let filter_mode = wgpu::FilterMode::Linear;
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("ISF Sampler"),
                address_mode_u: wgpu::AddressMode::ClampToEdge,
                address_mode_v: wgpu::AddressMode::ClampToEdge,
                address_mode_w: wgpu::AddressMode::ClampToEdge,
                mag_filter: filter_mode,
                min_filter: filter_mode,
                mipmap_filter: wgpu::MipmapFilterMode::Nearest,
                ..Default::default()
            })
        });

        // Default user params buffer
        let default_user_params = [0u8; 256];
        let default_user_params_buffer =
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Default User Params Buffer"),
                contents: &default_user_params,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });

        let Compiled {
            pipeline,
            bind_group_layout,
            user_params_binding,
        } = compiled;
        Self {
            pipeline,
            bind_group_layout,
            uniform_buffer,
            sampler,
            has_input_image,
            num_pass_buffers,
            num_imported_textures,
            num_preprocessor_textures,
            default_user_params_buffer,
            user_params_binding,
            surface_format,
        }
    }

    /// Create a bind group for rendering.
    ///
    /// - `input_view`: Required for filters, the input texture to process
    /// - `pass_buffer_views`: Pass buffer textures (empty for non-multi-pass)
    /// - `imported_views`: ISF IMPORTED image texture views (empty if none)
    /// - `preprocessor_views`: Preprocessor texture views (empty if none)
    /// - `user_params_buffer`: User params buffer (uses default if None)
    ///
    /// # Panics
    ///
    /// Panics if the pipeline was built with `has_input_image` but `input_view`
    /// is `None`.
    pub fn create_bind_group(
        &self,
        device: &wgpu::Device,
        input_view: Option<&wgpu::TextureView>,
        pass_buffer_views: &[&wgpu::TextureView],
        imported_views: &[&wgpu::TextureView],
        preprocessor_views: &[&wgpu::TextureView],
        user_params_buffer: Option<&wgpu::Buffer>,
    ) -> wgpu::BindGroup {
        self.create_bind_group_with_uniforms(
            device,
            &self.uniform_buffer,
            input_view,
            pass_buffer_views,
            imported_views,
            preprocessor_views,
            user_params_buffer,
        )
    }

    /// The same, its uniforms read from `uniforms` — a buffer of the
    /// caller's own, as large as [`ISFUniforms`] — not from the pipeline's
    /// one: for a pass that is drawn later, with others of this pipeline
    /// whose uniforms are not the same (see `Effect::apply_passes`).
    ///
    /// # Panics
    ///
    /// Panics if the pipeline was built with `has_input_image` but `input_view`
    /// is `None`.
    // The bind group's parts are distinct GPU resources; no shared invariant to bundle.
    #[allow(clippy::too_many_arguments)]
    pub fn create_bind_group_with_uniforms(
        &self,
        device: &wgpu::Device,
        uniforms: &wgpu::Buffer,
        input_view: Option<&wgpu::TextureView>,
        pass_buffer_views: &[&wgpu::TextureView],
        imported_views: &[&wgpu::TextureView],
        preprocessor_views: &[&wgpu::TextureView],
        user_params_buffer: Option<&wgpu::Buffer>,
    ) -> wgpu::BindGroup {
        let mut entries = vec![];
        let mut next_binding: u32 = 0;

        // Binding 0: Uniforms
        entries.push(wgpu::BindGroupEntry {
            binding: next_binding,
            resource: uniforms.as_entire_binding(),
        });
        next_binding += 1;

        // Sampler (if present)
        if let Some(sampler) = &self.sampler {
            entries.push(wgpu::BindGroupEntry {
                binding: next_binding,
                resource: wgpu::BindingResource::Sampler(sampler),
            });
            next_binding += 1;
        }

        // Input image (for filters)
        if self.has_input_image {
            let view = input_view.expect("Filter pipeline requires an input texture view");
            entries.push(wgpu::BindGroupEntry {
                binding: next_binding,
                resource: wgpu::BindingResource::TextureView(view),
            });
            next_binding += 1;
        }

        // Pass buffer textures
        for view in pass_buffer_views {
            entries.push(wgpu::BindGroupEntry {
                binding: next_binding,
                resource: wgpu::BindingResource::TextureView(view),
            });
            next_binding += 1;
        }

        // Imported image textures
        for view in imported_views {
            entries.push(wgpu::BindGroupEntry {
                binding: next_binding,
                resource: wgpu::BindingResource::TextureView(view),
            });
            next_binding += 1;
        }

        // Preprocessor texture views (after imported)
        for view in preprocessor_views {
            entries.push(wgpu::BindGroupEntry {
                binding: next_binding,
                resource: wgpu::BindingResource::TextureView(view),
            });
            next_binding += 1;
        }

        // User params (always last)
        let params_buf = user_params_buffer.unwrap_or(&self.default_user_params_buffer);
        entries.push(wgpu::BindGroupEntry {
            binding: self.user_params_binding,
            resource: params_buf.as_entire_binding(),
        });

        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("ISF Unified Bind Group"),
            layout: &self.bind_group_layout,
            entries: &entries,
        })
    }

    /// Convenience: create bind group for simple generator (no input, no passes, no imports)
    pub fn create_bind_group_with_params(
        &self,
        device: &wgpu::Device,
        user_params_buffer: &wgpu::Buffer,
    ) -> wgpu::BindGroup {
        self.create_bind_group(device, None, &[], &[], &[], Some(user_params_buffer))
    }

    /// Update uniforms
    pub fn update_uniforms(&self, queue: &wgpu::Queue, uniforms: &ISFUniforms) {
        queue.write_buffer(&self.uniform_buffer, 0, bytemuck::cast_slice(&[*uniforms]));
    }
}
