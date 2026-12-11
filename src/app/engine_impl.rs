//! Engine trait implementations for `VardaApp`.

use super::resolve::EffectChain;
use super::VardaApp;
use crate::deck::{Deck, Effect};
use crate::depth::preprocess::{AcquiredSensor, DepthPreprocessParams};
use crate::engine::traits::{
    AnalyzerCommands, AnalyzerQueries, AudioCommands, AudioQueries, DetectCommands, MacroCommands,
    MacroQueries, MixerCommands, MixerQueries, ModulationCommands, ModulationQueries,
    OutputCommands, OutputQueries, SurfaceCommands, SurfaceQueries,
};
use crate::engine::types::{
    AnalyzerScalarInfo, AnalyzerTypeInfo, AudioBandPreset, AudioDeviceSnapshot,
    AudioPassthroughSnapshot, AudioSnapshot, AudioSourceId, BlendMode, CameraId, ContentMapping,
    CrossfadeEasing, DeliveryHealthSnapshot, EffectTarget, LFOWaveform, MixerSnapshot,
    ModulationAssignmentSnapshot, ModulationSnapshot, ModulationSourceSnapshot,
    ModulationSourceSnapshotEntry, MonitorSnapshot, OutputSnapshot, OutputSource,
    OutputWindowSnapshot, ParamValue, ScalingMode, SurfaceAssignmentSnapshot, SurfaceOutputType,
    SurfaceSnapshot,
};
use crate::modulation::ModulationSource;

use anyhow::{Context as _, Result};

/// Effects every new deck starts with, in chain order. See `add_default_effects`.
const DEFAULT_DECK_EFFECTS: [&str; 2] = ["crop", "transform"];

/// The most shaders compiled ahead as Nida starts: a library of thousands
/// is compiled as it is used.
const MOST_WARMED: usize = 400;

/// Whether a setting `value`, taken from one frame, goes on another whose
/// own is `now`: of the same kind — or a number for a choice or a switch,
/// which is kept as one (`ShaderParams::set`). A frame whose shader is
/// not there has its saved choices as plain numbers (a saved show has one
/// kind of number); a colour never goes where a number is.
fn goes_on(now: &ParamValue, value: &ParamValue) -> bool {
    matches!(
        (now, value),
        (ParamValue::Float(_), ParamValue::Float(_))
            | (ParamValue::Long(_), ParamValue::Long(_) | ParamValue::Float(_))
            | (
                ParamValue::Bool(_),
                ParamValue::Bool(_) | ParamValue::Long(_) | ParamValue::Float(_)
            )
            | (ParamValue::Color(_), ParamValue::Color(_))
            | (ParamValue::Point2D(_), ParamValue::Point2D(_))
    )
}

/// Whether two settings of an effect are the same: numbers to a hair.
fn same_setting(a: &ParamValue, b: &ParamValue) -> bool {
    let near = |x: f32, y: f32| (x - y).abs() < 1e-6;
    match (a, b) {
        (ParamValue::Float(x), ParamValue::Float(y)) => near(*x, *y),
        (ParamValue::Bool(x), ParamValue::Bool(y)) => x == y,
        (ParamValue::Long(x), ParamValue::Long(y)) => x == y,
        (ParamValue::Color(x), ParamValue::Color(y)) => x.iter().zip(y).all(|(x, y)| near(*x, *y)),
        (ParamValue::Point2D(x), ParamValue::Point2D(y)) => {
            x.iter().zip(y).all(|(x, y)| near(*x, *y))
        }
        _ => false,
    }
}

/// Sanitize a float to the 0.0..=1.0 range with a fallback for NaN/Inf.
/// Used at every command boundary that accepts a unit-range float.
#[inline]
fn sanitize_unit(value: f32, fallback: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        fallback
    }
}

impl VardaApp {
    /// Cut the layer `deck_uuid`'s own mask, or take it away (see
    /// [`EngineCommand::SetLayerMask`]): the UUID of the effect carrying it,
    /// empty once none does.
    ///
    /// [`EngineCommand::SetLayerMask`]: crate::engine::EngineCommand::SetLayerMask
    pub(crate) fn set_layer_mask(
        &mut self,
        deck_uuid: &str,
        mask: Option<crate::engine::value::mask::EffectMask>,
    ) -> Result<String> {
        use crate::engine::value::mask::LAYER_MASK_EFFECT;
        let (ch, dk) = self.resolve_deck(deck_uuid)?;
        let carrier = self.layer_mask_carrier(ch, dk);
        let Some(mask) = mask else {
            // Every one: a carrier left without a mask would do nothing, but
            // one with a mask would still cut.
            while let Some(uuid) = self.layer_mask_carrier(ch, dk) {
                self.remove_effect(&uuid)?;
            }
            return Ok(String::new());
        };
        let uuid = match carrier {
            Some(uuid) => uuid,
            None => self.add_effect(EffectTarget::Deck(deck_uuid.to_string()), LAYER_MASK_EFFECT)?,
        };
        let location = self.resolve_effect(&uuid)?;
        if let Some(effect) = self.mixer.effect_at_mut(location) {
            effect.mask = Some(mask);
        }
        // As it is seen in the frame, it goes on the layer's picture: it
        // moves with the layer.
        self.mixer.masks_onto_picture();
        Ok(uuid)
    }

    /// The effect carrying the layer at `(ch, dk)`'s own mask, if any.
    fn layer_mask_carrier(&self, ch: usize, dk: usize) -> Option<String> {
        self.mixer
            .channels()
            .get(ch)
            .and_then(|c| c.decks.get(dk))
            .and_then(|slot| {
                slot.deck
                    .effects
                    .iter()
                    .find(|e| e.shader.name() == crate::engine::value::mask::LAYER_MASK_EFFECT)
                    .map(|e| e.uuid().to_owned())
            })
    }

    /// Put the layer `deck_uuid`'s picture in the frame `frame` — a
    /// `frame_*` filter (see [`crate::engine::value::frame`]) — in place of
    /// the frame it has, or with `None` take its frame away (see
    /// [`EngineCommand::SetLayerFrame`]): the UUID of the frame's effect,
    /// empty once the layer has none.
    ///
    /// The frame runs before the layer's Transform, so the layer is moved
    /// and scaled frame and all (after it, it would be a frame round the
    /// whole picture's place). A frame put in another's place keeps the
    /// settings changed on that one — its size, shape, colours — where it
    /// has the same; what was left as it came is the new frame's own.
    ///
    /// [`EngineCommand::SetLayerFrame`]: crate::engine::EngineCommand::SetLayerFrame
    pub(crate) fn set_layer_frame(&mut self, deck_uuid: &str, frame: Option<&str>) -> Result<String> {
        use crate::engine::value::frame::is_frame;
        let (ch, dk) = self.resolve_deck(deck_uuid)?;
        if let Some(name) = frame {
            // Asked before the old frame goes: a name that is no frame
            // leaves the layer as it was.
            let known = is_frame(name) && self.registry.filters().iter().any(|s| s.name() == name);
            if !known {
                anyhow::bail!("'{name}' is not a frame: GET /api/state/registry lists them (`frames`)");
            }
        }
        // The frames it has — one, unless a show was put together by hand —
        // and what was changed on the first of them. By the name each was
        // saved under: one whose shader is not there (a show from a newer
        // Nida) is a frame still, to be taken away or given up for another.
        let mut had: Vec<String> = Vec::new();
        let mut changed: Vec<(String, ParamValue)> = Vec::new();
        if let Some(slot) = self.mixer.channels().get(ch).and_then(|c| c.decks.get(dk)) {
            for effect in slot.deck.effects.iter().filter(|e| is_frame(&e.name())) {
                if had.is_empty() {
                    for (name, value) in &effect.params.values {
                        let as_it_came = effect.params.definitions.get(name).map(ParamValue::from_isf_input);
                        // Changed on this frame — or brought to it from the
                        // one before, where it was: as this frame comes or
                        // not, it is the operator's. (Picture inside, set on
                        // one frame, was lost at the frame after a frame
                        // that comes with it.)
                        let set = effect.carried.contains(name)
                            || !as_it_came.is_some_and(|came| same_setting(&came, value));
                        if set {
                            changed.push((name.clone(), *value));
                        }
                    }
                }
                had.push(effect.uuid().to_owned());
            }
        }
        // The new frame is made before the old one goes: one that cannot be
        // built leaves the layer in the frame it had.
        let target = EffectTarget::Deck(deck_uuid.to_string());
        let made = match frame {
            Some(name) => Some(self.add_effect(target.clone(), name)?),
            None => None,
        };
        for uuid in &had {
            self.remove_effect(uuid)?;
        }
        let Some(uuid) = made else {
            return Ok(String::new());
        };
        // Added last (before the layer's own mask): moved to just before
        // the layer's Transform.
        let places = self.mixer.channels().get(ch).and_then(|c| c.decks.get(dk)).map(|slot| {
            let effects = &slot.deck.effects;
            (
                effects.iter().position(|e| e.uuid() == uuid),
                effects.iter().position(|e| e.shader.name() == "transform"),
            )
        });
        if let Some((Some(from), Some(to))) = places {
            if to < from {
                self.move_effect(target, from, to)?;
            }
        }
        let location = self.resolve_effect(&uuid)?;
        if let Some(effect) = self.mixer.effect_at_mut(location) {
            for (name, value) in changed {
                let kept = effect.params.values.get(&name).is_some_and(|now| goes_on(now, &value));
                if kept {
                    effect.params.set(&name, value);
                    effect.carried.insert(name);
                }
            }
        }
        Ok(uuid)
    }

    /// Post-construction wiring every new shader deck needs before it joins a
    /// channel: start its CPU analyzers and acquire any device its
    /// `PREPROCESSORS` block requires.
    ///
    /// **Every** path that builds a deck must call this. There are two — the
    /// synchronous `add_deck` command and the UI's background loader
    /// (`spawn_deck_loads`, completed in `usecases/ui/runner.rs`) — and they
    /// silently diverged: a shader dropped from the Library skipped analyzer
    /// startup and device acquisition entirely, so a `depth_sensor` shader
    /// rendered against blank 1x1 textures with no error.
    ///
    /// Returns `Err` when a required preprocessor cannot be satisfied; the
    /// caller must discard the deck and surface the message.
    pub(crate) fn finalize_new_deck(&mut self, deck: &mut Deck) -> Result<()> {
        self.add_default_effects(deck);
        deck.ensure_preprocessor_analyzers(&self.analyzer_registry);
        let Some(metadata) = deck.shader().map(|s| s.metadata.clone()) else {
            return Ok(());
        };
        let name = deck.source_name().to_string();
        if let Some(sensor) = self.acquire_depth_preprocessor(&metadata, &name)? {
            deck.attach_depth_preprocessor(
                sensor.id,
                sensor.name,
                sensor.pipeline,
                DepthPreprocessParams::default(),
            );
        }
        Ok(())
    }

    /// Give a newly made deck the effects every deck starts with — crop, then
    /// transform, both identity at their defaults — so framing a source is
    /// always one click away rather than a trip to the effect library.
    ///
    /// Only for decks made new: a deck restored from a show, a preset, or a
    /// duplicate keeps exactly the chain it was saved with. Best effort — a
    /// shader library without one of these leaves it out rather than failing
    /// the deck.
    /// Compile ahead, on a thread of their own, the pipelines of the
    /// library's shaders (see `deck::warm`): an input or an effect added
    /// while the show runs then finds its pipeline there, where compiling
    /// it held the show for a few frames. What every layer has goes
    /// first, then the frames, then the rest by name. `NIDA_WARM=0` in the
    /// environment leaves it out.
    pub fn warm_pipelines(&self) {
        if std::env::var_os("NIDA_WARM").is_some_and(|set| set == "0") {
            log::info!("NIDA_WARM=0: no shaders compiled ahead");
            return;
        }
        let (filters, generators) = self.shaders_to_warm();
        crate::deck::warm::warm_in_background(self.context.clone(), filters, generators);
    }

    /// The library's filters and generators in the order they are compiled
    /// ahead in, no more in all than [`MOST_WARMED`] — the filters first.
    fn shaders_to_warm(&self) -> (Vec<crate::isf::ISFShader>, Vec<crate::isf::ISFShader>) {
        use crate::isf::ISFShader;
        let ordered = |shaders: Vec<&ISFShader>, first: &dyn Fn(&str) -> u8| {
            let mut shaders: Vec<ISFShader> = shaders.into_iter().cloned().collect();
            shaders.sort_by_cached_key(|shader| {
                let name = shader.name();
                (first(&name), name)
            });
            shaders.truncate(MOST_WARMED);
            shaders
        };
        let filters = ordered(self.registry.filters(), &|name| {
            if DEFAULT_DECK_EFFECTS.contains(&name) {
                0
            } else if crate::engine::value::frame::is_frame(name) {
                1
            } else {
                2
            }
        });
        let mut generators = ordered(self.registry.generators(), &|name| {
            u8::from(!name.starts_with("broadcast_"))
        });
        // A compute shader is made another way, and not compiled ahead.
        generators.retain(|shader| !shader.metadata.is_compute());
        generators.truncate(MOST_WARMED.saturating_sub(filters.len()));
        (filters, generators)
    }

    pub(crate) fn add_default_effects(&self, deck: &mut Deck) {
        let filters = self.registry.filters();
        for name in DEFAULT_DECK_EFFECTS {
            let Some(shader) = filters.iter().find(|s| s.name() == name) else {
                log::warn!("Default effect '{name}' is not in the shader library");
                continue;
            };
            match Effect::new(&self.context, (*shader).clone()) {
                Ok(effect) => deck.add_effect(effect),
                Err(e) => log::warn!("Default effect '{name}' could not be built: {e}"),
            }
        }
    }

    /// Acquire the depth sensor a shader's `PREPROCESSORS` block requires.
    ///
    /// `Ok(None)` when the shader declares no `depth_sensor` preprocessor; `Err`
    /// when it does but no sensor is available. `depth_sensor` is a *required*
    /// preprocessor, so callers must propagate the error and abandon the load
    /// rather than degrade to a deck with nothing to draw.
    /// See spec/depth-sensor-preprocessor.md § Device Acquisition.
    fn acquire_depth_preprocessor(
        &mut self,
        metadata: &crate::isf::ISFMetadata,
        shader_name: &str,
    ) -> Result<Option<AcquiredSensor>> {
        self.check_required_preprocessors(metadata, shader_name)?;
        crate::depth::preprocess::acquire_for_shader(
            &mut self.depth_manager,
            &self.context.device,
            metadata,
            shader_name,
        )
    }

    /// Reject a shader that declares a required preprocessor the engine cannot
    /// service. Requiredness is a registry property, so this stays correct as
    /// device-backed types are added.
    ///
    /// Unknown and optional types are *not* rejected — they degrade to default
    /// outputs, per /spec/effect-preprocessing.md Decision #2.
    fn check_required_preprocessors(
        &self,
        metadata: &crate::isf::ISFMetadata,
        shader_name: &str,
    ) -> Result<()> {
        for pp in &metadata.preprocessors {
            let ty = pp.preprocessor_type.as_str();
            let Some(category) = self.analyzer_registry.category_for(ty) else {
                log::warn!(
                    "Shader '{shader_name}' declares unknown preprocessor '{ty}'; \
                     its outputs will be blank"
                );
                continue;
            };
            if category.is_required() && ty != crate::depth::preprocess::PREPROCESSOR_TYPE {
                anyhow::bail!(
                    "Shader '{shader_name}' requires preprocessor '{ty}', which this build \
                     cannot provide."
                );
            }
        }
        Ok(())
    }
}

impl MixerCommands for VardaApp {
    fn set_crossfader(&mut self, position: f32) {
        let position = sanitize_unit(position, 0.5);
        self.mixer.snap_crossfader(position);
        if let Some(ref sender) = self.input.osc_feedback {
            sender.send_param("crossfader", position);
        }
    }

    fn start_auto_crossfade(&mut self, target: f32, duration_secs: f32, easing: CrossfadeEasing) {
        let target = sanitize_unit(target, 0.5);
        self.mixer.start_crossfade(target, duration_secs, easing);
    }

    fn start_beat_crossfade(&mut self, target: f32, beats: f32) {
        let target = sanitize_unit(target, 0.5);
        self.mixer.start_beat_crossfade(target, beats);
    }

    fn add_deck(&mut self, channel_uuid: &str, shader_name: &str) -> Result<String> {
        let channel_idx = self.resolve_channel(channel_uuid)?;
        let generators = self.registry.generators();
        let shader = generators
            .iter()
            .find(|s| s.name() == shader_name)
            .context("Shader not found")?;
        let shader_clone = (*shader).clone();
        let is_compute = shader_clone.metadata.is_compute();
        let mut deck = if is_compute {
            Deck::new_from_compute_shader(
                &self.context,
                shader_clone,
                self.render_width,
                self.render_height,
            )?
        } else {
            Deck::new(
                &self.context,
                shader_clone,
                self.render_width,
                self.render_height,
            )?
        };
        // Shared with the UI's background loader — see `finalize_new_deck`.
        // On failure the deck is dropped and the error surfaces as a toast.
        self.finalize_new_deck(&mut deck)?;
        let uuid = deck.uuid().to_string();
        let ch = self
            .mixer
            .channel_mut(channel_idx)
            .context("Invalid channel")?;
        let idx = ch.add_deck(deck);
        log::info!("Added deck {idx} to channel {channel_idx} with shader: {shader_name}");
        Ok(uuid)
    }

    fn add_image_deck(&mut self, channel_uuid: &str, path: &std::path::Path) -> Result<String> {
        let channel_idx = self.resolve_channel(channel_uuid)?;
        let mut deck =
            Deck::new_from_image(&self.context, path, self.render_width, self.render_height)?;
        let uuid = deck.uuid().to_string();
        self.add_default_effects(&mut deck);
        let ch = self
            .mixer
            .channel_mut(channel_idx)
            .context("Invalid channel")?;
        let name = deck.source_name().to_string();
        let idx = ch.add_deck(deck);
        log::info!("Added image deck {idx} to channel {channel_idx}: {name}");
        Ok(uuid)
    }

    fn add_video_deck(&mut self, channel_uuid: &str, path: &std::path::Path) -> Result<String> {
        let channel_idx = self.resolve_channel(channel_uuid)?;
        let mut deck =
            Deck::new_from_video(&self.context, path, self.render_width, self.render_height)?;
        let uuid = deck.uuid().to_string();
        self.add_default_effects(&mut deck);
        let ch = self
            .mixer
            .channel_mut(channel_idx)
            .context("Invalid channel")?;
        let name = deck.source_name().to_string();
        let idx = ch.add_deck(deck);
        log::info!("Added video deck {idx} to channel {channel_idx}: {name}");
        Ok(uuid)
    }

    fn add_solid_color_deck(&mut self, channel_uuid: &str, color: [f32; 4]) -> Result<String> {
        let channel_idx = self.resolve_channel(channel_uuid)?;
        let mut deck =
            Deck::new_solid_color(&self.context, color, self.render_width, self.render_height)?;
        let uuid = deck.uuid().to_string();
        self.add_default_effects(&mut deck);
        let ch = self
            .mixer
            .channel_mut(channel_idx)
            .context("Invalid channel")?;
        let name = deck.source_name().to_string();
        let idx = ch.add_deck(deck);
        log::info!("Added solid color deck {idx} to channel {channel_idx}: {name}");
        Ok(uuid)
    }

    fn add_camera_deck(
        &mut self,
        channel_uuid: &str,
        camera_id: CameraId,
        mode: Option<crate::engine::value::camera::CameraMode>,
    ) -> Result<String> {
        let channel_idx = self.resolve_channel(channel_uuid)?;
        let cam_name = self
            .camera_manager
            .devices()
            .iter()
            .find(|d| d.id == camera_id)
            .map_or_else(|| format!("Camera {camera_id}"), |d| d.name.clone());
        // Open already — another input shows it — it shows at once. Else it
        // starts in the background, and the deck waits for it, black, as a
        // show's camera not plugged in does (see `reconcile_cameras`):
        // starting takes macOS a moment — up to `OPEN_WAIT` for a device
        // that hangs — and the outputs drew nothing while the show waited.
        let open = self.camera_manager.is_active(camera_id);
        let (bound, (src_w, src_h)) = if open {
            let size = self
                .camera_manager
                .open_camera(camera_id, &self.context.device, mode)?;
            (camera_id, size)
        } else {
            let size = mode.map_or((1920, 1080), |m| (m.width, m.height));
            (crate::camera::UNBOUND_CAMERA, size)
        };
        let mut deck = Deck::new_from_camera(
            &self.context,
            bound,
            &cam_name,
            src_w,
            src_h,
            self.render_width,
            self.render_height,
        )?;
        deck.camera_mode = mode;
        deck.camera_device = self.camera_manager.unique_id(camera_id).map(str::to_string);
        self.read_as_its_camera_is(&mut deck);
        let uuid = deck.uuid().to_string();
        if !open {
            // What fails before the camera starts (not there, no access)
            // fails the add, nothing left behind.
            // At the format its other layers have (see `read_as_its_camera_is`).
            self.camera_manager.open_in_background(
                camera_id,
                deck.camera_mode,
                vec![uuid.clone()],
                true,
            )?;
        }
        self.add_default_effects(&mut deck);
        let ch = self
            .mixer
            .channel_mut(channel_idx)
            .context("Invalid channel")?;
        let idx = ch.add_deck(deck);
        log::info!("Added camera deck {idx} to channel {channel_idx}: {cam_name}");
        Ok(uuid)
    }

    fn add_screen_capture_deck(
        &mut self,
        channel_uuid: &str,
        target: &crate::scene::CaptureTargetConfig,
        options: crate::screen_capture::backend::CaptureConfig,
    ) -> Result<String> {
        let channel_idx = self.resolve_channel(channel_uuid)?;
        let identity = crate::screen_capture::backend::TargetIdentity::from(target);
        let info = self
            .screen_capture_manager
            .find_target(&identity)
            .cloned()
            .with_context(|| {
                format!(
                    "No capture target matches '{}' — rescan and try again",
                    target.label()
                )
            })?;
        // A display is kept by its own identity, not only the name it was
        // picked by (see `TargetIdentity::bound_to`).
        let identity = identity.bound_to(&info);

        // Capped at the show's size: a 4K display in a 1080p show is not moved
        // at 33 MB a frame only to be scaled down after. The cap is a bound —
        // the capture fits the target's pixels within it, in the target's own
        // shape — so it is the show's size itself, not the target's fitted
        // into it: the target's size is in points, and on a Retina or scaled
        // display that fit halved the picture (a 4K screen "looks like
        // 1920×1080" came at 1920×1080 into a 4K show, blurred).
        // See spec/screen-capture.md § Performance.
        let config = crate::screen_capture::backend::CaptureConfig {
            scale_to: options
                .scale_to
                .or(Some((self.render_width, self.render_height))),
            ..options
        };
        let (capture_id, src_w, src_h) = self
            .screen_capture_manager
            .open(&info, config.clone(), &self.context.device)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        // A screen or window another input captures already is shared as it
        // runs: this input shows and saves the rate, crop and cursor it is
        // captured with, not those asked for it. Those were never sent —
        // until its first change of anything sent its settings whole, and
        // wrote over the other input's crop.
        let config = self.as_its_capture_runs(capture_id, config);
        let mut deck = Deck::new_from_screen_capture(
            &self.context,
            crate::deck::ScreenCaptureState {
                capture_id,
                identity,
                config,
                given: Vec::new(),
                listed_as: Some(info.label.clone()),
                presentation: None,
            },
            &info.label,
            src_w,
            src_h,
            self.render_width,
            self.render_height,
        )
        .inspect_err(|_| self.screen_capture_manager.release(capture_id))?;
        let uuid = deck.uuid().to_string();
        self.add_default_effects(&mut deck);
        let ch = self
            .mixer
            .channel_mut(channel_idx)
            .context("Invalid channel")?;
        let idx = ch.add_deck(deck);
        log::info!(
            "Added screen capture deck {idx} to channel {channel_idx}: {}",
            info.label
        );
        Ok(uuid)
    }

    fn add_tap_deck(
        &mut self,
        channel_uuid: &str,
        source: &crate::scene::TapSourceConfig,
    ) -> Result<String> {
        let channel_idx = self.resolve_channel(channel_uuid)?;
        let tap_source = self.tap_source_meant(source);
        // A bus that is not there is no source to add a layer of: said, as
        // any UUID that names nothing is. (A layer of one that goes later
        // stays, and shows nothing till it is given another source.)
        let bus_size = match &tap_source {
            crate::deck::TapSource::Bus(bus) => {
                let size = self
                    .production_buses
                    .picture_sizes((self.render_width, self.render_height))
                    .get(bus)
                    .copied()
                    .with_context(|| format!("No bus with UUID '{bus}'"))?;
                Some(size)
            }
            _ => None,
        };
        let label = tap_source.label(&self.channel_labels(), &self.bus_labels());
        let mut deck = Deck::new_from_tap(
            &self.context,
            tap_source,
            &label,
            self.render_width,
            self.render_height,
        )?;
        // A bus's picture is its region of the master, at that region's
        // size (kept so every frame: `Mixer::prepare_taps`).
        if let Some((width, height)) = bus_size {
            deck.set_external_source_size(width, height);
            // A bus's region is seldom the show's shape: all of it is
            // shown, as a picture or a clip is, till the operator crops it.
            deck.set_scaling_mode(crate::deck::ScalingMode::Fit);
        }
        let uuid = deck.uuid().to_string();
        self.add_default_effects(&mut deck);
        // Another input as a layer shows what is under it wherever that input
        // is clear, as the input does on air. A bus's picture is whole — but
        // shown at its own shape, the layer is clear round it, and what is
        // under shows there: a bus placed over a background.
        if matches!(
            source,
            crate::scene::TapSourceConfig::Channel { .. } | crate::scene::TapSourceConfig::Bus { .. }
        ) {
            deck.set_transparent(true);
        }
        let ch = self
            .mixer
            .channel_mut(channel_idx)
            .context("Invalid channel")?;
        let idx = ch.add_deck(deck);
        log::info!("Added tap deck {idx} to channel {channel_idx}: {label}");
        Ok(uuid)
    }

    fn set_tap_source(
        &mut self,
        deck_uuid: &str,
        source: &crate::scene::TapSourceConfig,
    ) -> Result<()> {
        let (ch, dk) = self.resolve_deck(deck_uuid)?;
        let labels = self.channel_labels();
        let buses = self.bus_labels();
        let new_source = self.tap_source_meant(source);
        if let crate::deck::TapSource::Bus(bus) = &new_source {
            if !self.production_buses.contains(bus) {
                anyhow::bail!("No bus with UUID '{bus}'");
            }
        }
        // A channel's or the master's picture is as large as the show's; a
        // bus's as its region, set as its picture comes.
        let (width, height) = (self.render_width, self.render_height);
        let deck = &mut self.mixer.channels_mut()[ch].decks[dk].deck;
        let state = deck
            .tap
            .as_mut()
            .context("Deck is not a tap and has no source to repoint")?;
        let was_a_bus = matches!(state.source, crate::deck::TapSource::Bus(_));
        state.source = new_source;
        let label = state.source.label(&labels, &buses);
        let is_a_bus = matches!(state.source, crate::deck::TapSource::Bus(_));
        deck.set_source_name(format!("🔁 {label}"));
        if was_a_bus && !is_a_bus {
            deck.set_external_source_size(width, height);
        }
        Ok(())
    }

    fn set_screen_capture_target(
        &mut self,
        deck_uuid: &str,
        target: &crate::scene::CaptureTargetConfig,
    ) -> Result<()> {
        use crate::screen_capture::backend::TargetIdentity;
        use crate::screen_capture::UNBOUND_CAPTURE_ID;
        let (ch, dk) = self.resolve_deck(deck_uuid)?;
        let deck = &self.mixer.channels()[ch].decks[dk].deck;
        let state = deck
            .screen_capture
            .as_ref()
            .context("Deck is not a screen capture: it has no screen or window to pick")?;
        // Its window is its show's, found once PowerPoint plays it.
        anyhow::ensure!(
            state.presentation.is_none(),
            "A PowerPoint input captures its own show's window"
        );
        let identity = TargetIdentity::from(target);
        let info = self
            .screen_capture_manager
            .find_target(&identity)
            .cloned()
            .with_context(|| {
                format!(
                    "No capture target matches '{}' — rescan and try again",
                    target.label()
                )
            })?;
        // Picked now: a display is kept by its own identity from here on
        // (see `TargetIdentity::bound_to`).
        let identity = identity.bound_to(&info);
        // Its settings stay (see `CaptureConfig::repointed`).
        let mut config = state.config.clone().repointed(&state.identity, &info);
        config.scale_to = config
            .scale_to
            .or(Some((self.render_width, self.render_height)));
        let held = state.capture_id;
        let pending = state.given.clone();
        // Named after what it captured, it is named after what it captures
        // now; a name given it stays. What it was named after is kept with
        // it (`ScreenCaptureState::listed_as`): a window's input whose app
        // is closed has nothing else to hold its name against — the show
        // keeps the window by its app's bundle id, not by what the app is
        // called — and a name that only reads as a capture's may be a
        // preset's ("🖥 Slides"). An input with no such record, of a show
        // saved before 0.9.9, is held against what it captures, as before:
        // a window's, its app closed, then keeps its name — nothing tells
        // it from one given it.
        let named_after_its_target = deck.source_name().strip_prefix("🖥 ").is_some_and(|name| {
            state.listed_as.as_deref() == Some(name)
                || name == crate::scene::CaptureTargetConfig::from(&state.identity).label()
                || self.screen_capture_manager.label(held) == Some(name)
        });
        let (capture_id, width, height) = self
            .screen_capture_manager
            .open(&info, config.clone(), &self.context.device)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        // A capture another input already runs is shared as that one set it
        // — what is on air does not change under it — and this input shows
        // and saves what it runs with. Its own, picked again, keeps its own.
        let its_own = capture_id == held;
        let config = if its_own {
            config
        } else {
            self.as_its_capture_runs(capture_id, config)
        };
        let deck = &mut self.mixer.channels_mut()[ch].decks[dk].deck;
        deck.rebind_screen_capture(capture_id, identity, config, width, height);
        // Its own: what it was given this frame and has not yet sent down
        // still is to be. Another's has nothing of this input's to be
        // given: one running already is shared as it runs — sent all the
        // same, this input's settings wrote over a crop an input of that
        // capture had set the same frame — and one opened new was opened as
        // this input is set.
        if let Some(state) = deck.screen_capture.as_mut().filter(|_| its_own) {
            state.given = pending;
        }
        if named_after_its_target {
            deck.set_source_name(format!("🖥 {}", info.label));
            // And that is what it is named after from here on.
            if let Some(state) = deck.screen_capture.as_mut() {
                state.listed_as = Some(info.label.clone());
            }
        }
        // The one it held, let go: when that is the one opened — its own
        // screen picked again — the holder just counted for it.
        if held != UNBOUND_CAPTURE_ID {
            self.screen_capture_manager.release(held);
        }
        log::info!(
            "Screen capture deck {deck_uuid} now captures '{}'",
            info.label
        );
        Ok(())
    }

    fn add_depth_sensor_deck(
        &mut self,
        channel_uuid: &str,
        depth_sensor_id: crate::depth::DepthSensorId,
    ) -> Result<String> {
        let channel_idx = self.resolve_channel(channel_uuid)?;
        let name = self
            .depth_manager
            .devices()
            .iter()
            .find(|d| d.id == depth_sensor_id)
            .map_or_else(
                || format!("Depth Sensor {depth_sensor_id}"),
                |d| d.name.clone(),
            );
        let (src_w, src_h) = crate::depth::open_depth_sensor(
            &mut self.depth_manager,
            depth_sensor_id,
            &self.context.device,
        )?;
        let mut deck = Deck::new_from_depth_sensor(
            &self.context,
            depth_sensor_id,
            &name,
            src_w,
            src_h,
            self.render_width,
            self.render_height,
        )?;
        let uuid = deck.uuid().to_string();
        self.add_default_effects(&mut deck);
        let ch = self
            .mixer
            .channel_mut(channel_idx)
            .context("Invalid channel")?;
        let idx = ch.add_deck(deck);
        log::info!("Added depth sensor deck {idx} to channel {channel_idx}: {name}");
        Ok(uuid)
    }

    fn remove_deck(&mut self, deck_uuid: &str) -> Result<()> {
        let (channel_idx, deck_idx) = self.resolve_deck(deck_uuid)?;
        let was_powerpoint = self.powerpoint_decks().iter().any(|d| d == deck_uuid);
        let was_slides = self.slides_decks().iter().any(|d| d == deck_uuid);
        // Release external resources before removal. The held identifiers are
        // read out first so the mixer borrow ends before the managers are
        // touched.
        //
        // Reconciled against every other live deck, not released outright: a
        // stream receiver is shared by URL, so stopping it because *this* deck
        // is going away would freeze another deck that is on air from the same
        // feed. See `HeldResources::minus`.
        let held = self
            .mixer
            .channels()
            .get(channel_idx)
            .and_then(|ch| ch.decks.get(deck_idx))
            .map(|slot| crate::app::HeldResources::of(&slot.deck));
        if let Some(held) = held {
            let survivors: Vec<crate::app::HeldResources> = self
                .mixer
                .channels()
                .iter()
                .enumerate()
                .flat_map(|(c, ch)| {
                    ch.decks
                        .iter()
                        .enumerate()
                        .map(move |(d, slot)| (c, d, slot))
                })
                .filter(|(c, d, _)| !(*c == channel_idx && *d == deck_idx))
                .map(|(_, _, slot)| crate::app::HeldResources::of(&slot.deck))
                .collect();
            let still_held = crate::app::HeldResources::union(&survivors);
            self.release_held_resources(held.minus(&still_held));
        }
        let ch = self
            .mixer
            .channel_mut(channel_idx)
            .context("Invalid channel")?;
        // Capture effect UUIDs before removal so their modulation goes with them.
        let effect_uuids: Vec<String> = ch.decks[deck_idx]
            .deck
            .effects
            .iter()
            .map(|e| e.uuid().to_owned())
            .collect();
        ch.remove_deck(deck_idx);
        log::info!("Removed deck {deck_uuid} from channel {channel_idx}");
        // Deleted for good: no bus keeps it (see `BusBank::forget`), and no
        // rundown step.
        self.production_buses.forget(deck_uuid);
        self.rundown_forget_source(deck_uuid);
        self.mixer
            .modulation_mut()
            .remove_assignments_with_prefix(&format!("deck_{deck_uuid}:"));
        for fx_uuid in &effect_uuids {
            self.mixer
                .modulation_mut()
                .remove_assignments_with_prefix(&format!("fx_{fx_uuid}:"));
        }
        // A lane is where this deck sits in show time, so it leaves with the
        // deck. See /spec/arrangement.md § A lane is a deck.
        self.drop_lane(deck_uuid);
        // PowerPoint's sound is every PowerPoint input's: tied to this one,
        // it goes to one still there rather than with it.
        let other = self
            .powerpoint_decks()
            .into_iter()
            .find(|d| d != deck_uuid)
            .filter(|_| was_powerpoint);
        if let Some(other) = other {
            self.audio_mix.retie_app_inputs(
                crate::presentation::powerpoint::POWERPOINT_ID,
                deck_uuid,
                &other,
            );
        }
        // Web talks' sound is every Slides input's, so too.
        let other = self
            .slides_decks()
            .into_iter()
            .find(|d| d != deck_uuid)
            .filter(|_| was_slides);
        if let Some(other) = other {
            self.audio_mix
                .retie_app_inputs(crate::audio::app_sound::WEB_TALKS, deck_uuid, &other);
        }
        // So does a camera's sound, added with it.
        self.audio_mix.remove_inputs_of_deck(deck_uuid);
        Ok(())
    }

    fn move_deck(
        &mut self,
        deck_uuid: &str,
        dst_channel_uuid: &str,
        before_deck_uuid: Option<&str>,
    ) -> Result<()> {
        let (src_ch, src_deck) = self.resolve_deck(deck_uuid)?;
        let dst_ch = self.resolve_channel(dst_channel_uuid)?;
        if let Some(before) = before_deck_uuid {
            let in_dst = self.mixer.channels()[dst_ch]
                .decks
                .iter()
                .any(|s| s.deck.uuid() == before);
            if !in_dst {
                return Err(super::resolve::UnknownEntity {
                    kind: "deck",
                    uuid: before.to_string(),
                }
                .into());
            }
            if before == deck_uuid {
                return Ok(());
            }
        } else if src_ch == dst_ch && src_deck + 1 == self.mixer.channels()[src_ch].decks.len() {
            // Already at the end.
            return Ok(());
        }
        let channels = self.mixer.channels_mut();
        let Some(slot) = channels[src_ch].remove_deck_slot(src_deck) else {
            anyhow::bail!("deck '{deck_uuid}' vanished during move");
        };
        // The anchor's position is read after the removal, which shifts it
        // when the deck moves within its own channel.
        let at = channels[dst_ch].insert_deck_slot_before(slot, before_deck_uuid);
        log::info!("Moved deck {deck_uuid} from ch{src_ch} to ch{dst_ch} position {at}");
        Ok(())
    }

    fn reorder_deck(&mut self, channel_uuid: &str, from_idx: usize, to_idx: usize) -> Result<()> {
        let channel_idx = self.resolve_channel(channel_uuid)?;
        if from_idx == to_idx {
            return Ok(());
        }
        let channel = self
            .mixer
            .channel_mut(channel_idx)
            .context("Invalid channel")?;
        if from_idx >= channel.decks.len() || to_idx >= channel.decks.len() {
            anyhow::bail!(
                "reorder_deck: ordinals {from_idx}->{to_idx} out of range for {} decks",
                channel.decks.len()
            );
        }
        let slot = channel.decks.remove(from_idx);
        channel.decks.insert(to_idx, slot);
        log::info!("Reordered deck in ch {channel_uuid}: {from_idx} -> {to_idx}");
        Ok(())
    }

    fn set_deck_opacity(&mut self, deck_uuid: &str, opacity: f32) -> Result<()> {
        let (ch, dk) = self.resolve_deck(deck_uuid)?;
        self.mixer.channels_mut()[ch].decks[dk].opacity = sanitize_unit(opacity, 1.0);
        Ok(())
    }

    fn set_deck_blend_mode(&mut self, deck_uuid: &str, mode: BlendMode) -> Result<()> {
        let (ch, dk) = self.resolve_deck(deck_uuid)?;
        self.mixer.channels_mut()[ch].decks[dk].blend_mode = mode;
        Ok(())
    }

    fn set_deck_solo(&mut self, deck_uuid: &str, solo: bool) -> Result<()> {
        let (ch, dk) = self.resolve_deck(deck_uuid)?;
        self.mixer.channels_mut()[ch].set_deck_solo(dk, solo);
        Ok(())
    }

    fn set_deck_mute(&mut self, deck_uuid: &str, mute: bool) -> Result<()> {
        let (ch, dk) = self.resolve_deck(deck_uuid)?;
        self.mixer.channels_mut()[ch].set_deck_mute(dk, mute);
        Ok(())
    }

    fn set_deck_scaling_mode(&mut self, deck_uuid: &str, mode: ScalingMode) -> Result<()> {
        let (ch, dk) = self.resolve_deck(deck_uuid)?;
        self.mixer.channels_mut()[ch].decks[dk]
            .deck
            .set_scaling_mode(mode);
        Ok(())
    }

    fn set_deck_transparent(&mut self, deck_uuid: &str, transparent: bool) -> Result<()> {
        let (ch, dk) = self.resolve_deck(deck_uuid)?;
        self.mixer.channels_mut()[ch].decks[dk]
            .deck
            .set_transparent(transparent);
        Ok(())
    }

    fn set_channel_opacity(&mut self, channel_uuid: &str, opacity: f32) -> Result<()> {
        let ch = self.resolve_channel(channel_uuid)?;
        self.mixer.channels_mut()[ch].opacity = sanitize_unit(opacity, 1.0);
        Ok(())
    }

    fn set_channel_blend_mode(&mut self, channel_uuid: &str, mode: BlendMode) -> Result<()> {
        let ch = self.resolve_channel(channel_uuid)?;
        self.mixer.channels_mut()[ch].blend_mode = mode;
        Ok(())
    }

    fn add_channel(&mut self) -> Result<String> {
        let idx = self
            .mixer
            .add_channel(&self.context, self.render_width, self.render_height)?;
        Ok(self.mixer.channels()[idx].uuid().to_string())
    }

    fn remove_channel(&mut self, channel_uuid: &str) -> Result<()> {
        let channel_idx = self.resolve_channel(channel_uuid)?;
        // Asked before anything is torn down, because a refusal has to leave the
        // channel exactly as it was rather than empty.
        if self.mixer.channels().len() <= 2 {
            anyhow::bail!("Cannot remove channel (minimum 2 required)")
        }

        // Through the deck path rather than dropping the column wholesale, so a
        // camera, a depth sensor, a stream receiver, and an arrangement lane all
        // leave with the deck that held them, exactly as they do when the deck is
        // removed on its own.
        let channel = &self.mixer.channels()[channel_idx];
        let decks: Vec<String> = channel
            .decks
            .iter()
            .map(|slot| slot.deck.uuid().to_string())
            .collect();
        let effects: Vec<String> = channel
            .effects
            .iter()
            .map(|effect| effect.uuid().to_string())
            .collect();
        // Layers elsewhere showing it (another input as a layer) go with it:
        // left, one had nothing to show but kept its border, drawn where the
        // picture was. The same undo brings them back.
        let showing: Vec<String> = self
            .mixer
            .channels()
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != channel_idx)
            .flat_map(|(_, ch)| &ch.decks)
            .filter(|slot| {
                matches!(
                    slot.deck.tap.as_ref().map(|t| &t.source),
                    Some(crate::deck::TapSource::Channel(uuid)) if uuid == channel_uuid
                )
            })
            .map(|slot| slot.deck.uuid().to_string())
            .collect();
        for uuid in decks.into_iter().chain(showing) {
            if let Err(e) = self.remove_deck(&uuid) {
                log::warn!("Removing deck {uuid} with its channel: {e}");
            }
        }
        for uuid in effects {
            self.mixer
                .modulation_mut()
                .remove_assignments_with_prefix(&format!("fx_{uuid}:"));
        }
        // The fader's own curves. A key that can never resolve again would be
        // persisted and reloaded as dead weight.
        self.mixer
            .modulation_mut()
            .remove_assignments_with_prefix(&format!("ch_{channel_uuid}:"));

        if self.mixer.remove_channel(channel_idx) {
            // Deleted for good: no bus keeps it (see `BusBank::forget`); its
            // decks went through `remove_deck`, which let go of each.
            self.production_buses.forget(channel_uuid);
            self.rundown_forget_source(channel_uuid);
            // Selection fixup is handled by the UI consumer (UIRunner)
            Ok(())
        } else {
            anyhow::bail!("Cannot remove channel (minimum 2 required)")
        }
    }

    fn add_effect(&mut self, target: EffectTarget, shader_name: &str) -> Result<String> {
        let chain = self.resolve_effect_target(&target)?;
        if let EffectChain::Deck {
            channel_idx,
            deck_idx,
        } = chain
        {
            if shader_name == crate::engine::value::mask::LAYER_MASK_EFFECT
                && self.layer_mask_carrier(channel_idx, deck_idx).is_some()
            {
                anyhow::bail!(
                    "A layer has one mask of its own: set it with PUT /api/decks/{{uuid}}/mask"
                );
            }
        }
        let filters = self.registry.filters();
        let shader = filters
            .iter()
            .find(|s| s.name() == shader_name)
            .context("Filter shader not found")?;
        match chain {
            EffectChain::Deck {
                channel_idx,
                deck_idx,
            } => {
                // Clone off the registry borrow so the device manager can be
                // borrowed mutably for acquisition.
                let shader = (*shader).clone();
                let metadata = shader.metadata.clone();
                drop(filters);
                // Acquire before mutating the deck so a missing sensor leaves the
                // effect chain untouched rather than half-added.
                let already_attached = self
                    .mixer
                    .channels()
                    .get(channel_idx)
                    .and_then(|c| c.decks.get(deck_idx))
                    .is_some_and(|s| s.deck.depth_prepro.is_some());
                let acquired = if already_attached {
                    // The deck's source shader already holds a session; reuse it
                    // rather than opening the device a second time.
                    None
                } else {
                    self.acquire_depth_preprocessor(&metadata, shader_name)?
                };

                let effect = Effect::new(&self.context, shader)?;
                let uuid = effect.uuid().to_owned();
                let ch = self
                    .mixer
                    .channel_mut(channel_idx)
                    .context("Invalid channel")?;
                let deck = &mut ch.decks[deck_idx].deck;
                deck.add_effect(effect);
                deck.ensure_preprocessor_analyzers(&self.analyzer_registry);
                if let Some(sensor) = acquired {
                    deck.attach_depth_preprocessor(
                        sensor.id,
                        sensor.name,
                        sensor.pipeline,
                        DepthPreprocessParams::default(),
                    );
                } else if already_attached {
                    deck.rebind_depth_preprocessor_slots();
                }
                log::info!("Added effect {shader_name} to deck chain ({uuid})");
                Ok(uuid)
            }
            EffectChain::Channel { channel_idx } => {
                if crate::depth::preprocess::requested_device(&shader.metadata).is_some() {
                    anyhow::bail!(
                        "Effect '{shader_name}' requires a depth sensor, which is only \
                         available on deck effect chains — not channel or master chains."
                    );
                }
                let effect = Effect::new_with_format(
                    &self.context,
                    (*shader).clone(),
                    self.context.compositing_format,
                )?;
                let uuid = effect.uuid().to_owned();
                let ch = self
                    .mixer
                    .channel_mut(channel_idx)
                    .context("Invalid channel")?;
                ch.add_effect(effect);
                log::info!("Added channel effect {shader_name} ({uuid})");
                Ok(uuid)
            }
            EffectChain::Master => {
                if crate::depth::preprocess::requested_device(&shader.metadata).is_some() {
                    anyhow::bail!(
                        "Effect '{shader_name}' requires a depth sensor, which is only \
                         available on deck effect chains — not channel or master chains."
                    );
                }
                let effect = Effect::new_with_format(
                    &self.context,
                    (*shader).clone(),
                    self.context.compositing_format,
                )?;
                let uuid = effect.uuid().to_owned();
                self.mixer.add_master_effect(effect);
                log::info!("Added master effect {shader_name} ({uuid})");
                Ok(uuid)
            }
        }
    }

    fn remove_effect(&mut self, effect_uuid: &str) -> Result<()> {
        let location = self.resolve_effect(effect_uuid)?;
        let (chain, idx) = self.mixer.effect_chain_at_mut(location);
        chain.remove(idx);
        // If that effect was the deck's only depth-sensor consumer, stop holding
        // the device — otherwise a capture thread and three GPU passes stay alive
        // for nothing. Two-step because the deck borrow must end before the
        // manager is touched.
        if let crate::mixer::EffectLocation::Deck {
            channel_idx: ch,
            deck_idx: dk,
            ..
        } = location
        {
            let released = self
                .mixer
                .channel_mut(ch)
                .and_then(|c| c.decks.get_mut(dk))
                .and_then(|s| s.deck.detach_depth_preprocessor_if_unused());
            if let Some(sensor_id) = released {
                self.depth_manager.release(sensor_id);
            }
        }
        // The effect's modulation assignments die with it — otherwise they point
        // at a UUID that no longer resolves.
        self.mixer
            .modulation_mut()
            .remove_assignments_with_prefix(&format!("fx_{effect_uuid}:"));
        Ok(())
    }

    fn toggle_effect(&mut self, effect_uuid: &str) -> Result<()> {
        let location = self.resolve_effect(effect_uuid)?;
        let (chain, idx) = self.mixer.effect_chain_at_mut(location);
        chain[idx].enabled = !chain[idx].enabled;
        Ok(())
    }

    fn move_effect(&mut self, target: EffectTarget, from_idx: usize, to_idx: usize) -> Result<()> {
        let chain = self.resolve_effect_target(&target)?;
        if from_idx == to_idx {
            return Ok(());
        }
        let effects = match chain {
            EffectChain::Deck {
                channel_idx,
                deck_idx,
            } => {
                &mut self.mixer.channels_mut()[channel_idx].decks[deck_idx]
                    .deck
                    .effects
            }
            EffectChain::Channel { channel_idx } => {
                &mut self.mixer.channels_mut()[channel_idx].effects
            }
            EffectChain::Master => self.mixer.master_effects_mut(),
        };
        if from_idx >= effects.len() || to_idx >= effects.len() {
            anyhow::bail!(
                "move_effect: ordinals {from_idx}->{to_idx} out of range for {} effects",
                effects.len()
            );
        }
        let effect = effects.remove(from_idx);
        effects.insert(to_idx, effect);
        if let EffectChain::Deck {
            channel_idx,
            deck_idx,
        } = chain
        {
            if let Some(slot) = self
                .mixer
                .channel_mut(channel_idx)
                .and_then(|c| c.decks.get_mut(deck_idx))
            {
                slot.deck.settle_layer_mask();
                slot.deck.masks_onto_picture(false);
            }
        }
        Ok(())
    }

    fn set_transition(&mut self, shader_name: Option<&str>) -> Result<()> {
        match shader_name {
            None => {
                self.mixer.clear_transition();
                Ok(())
            }
            Some(name) => {
                let shader = self
                    .registry
                    .get(name)
                    .context("Transition shader not found")?;
                self.mixer.set_transition(&self.context, shader.clone())
            }
        }
    }

    fn set_tonemap_mode(&mut self, mode: crate::renderer::tonemap::TonemapMode) {
        self.mixer.set_tonemap_mode(&self.context.queue, mode);
    }

    fn load_lut(&mut self, filename: &str) -> Result<()> {
        let lut_dir = self.session.workspace.varda_dir().join("luts");
        let path = lut_dir.join(filename);
        let parsed = crate::renderer::lut::parse_lut_file(&path)?;
        self.mixer.load_lut(
            &self.context.device,
            &self.context.queue,
            &parsed,
            filename.to_string(),
        );
        Ok(())
    }

    fn unload_lut(&mut self) {
        self.mixer.unload_lut();
    }

    fn set_param(&mut self, path: &str, value: ParamValue) {
        // Typed routing preserves Color/Point2D for shader/effect params; scalar
        // paths flatten internally. OSC feedback stays a scalar f32.
        let feedback_value = crate::param_router::param_value_to_norm_f32(&value);
        match crate::param_router::apply_typed_param_by_path(&mut self.mixer, path, value) {
            Ok(()) => {
                self.note_live_route_write(path, feedback_value);
                // Broadcast to OSC feedback targets
                if let Some(ref sender) = self.input.osc_feedback {
                    if sender.has_targets() {
                        sender.send_param(path, feedback_value);
                    }
                }
            }
            Err(e) => log::warn!("API set_param route failed ({path}): {e}"),
        }
    }
}

// ── Audio trait implementations ─────────────────────────────────────

impl AudioCommands for VardaApp {
    fn open_audio_source(&mut self, source_id: AudioSourceId) -> Result<()> {
        self.audio_manager
            .open_source(source_id)
            .map_err(|e| anyhow::anyhow!("Failed to open audio source: {e}"))
    }

    fn close_audio_source(&mut self, source_id: AudioSourceId) {
        self.audio_manager.close_source(source_id);
    }

    fn scan_audio_devices(&mut self) {
        self.audio_manager.scan_devices();
    }
}

impl AudioQueries for VardaApp {
    fn audio_snapshot(&self) -> AudioSnapshot {
        let primary_audio = self.audio_manager.get_primary_data();
        let active_ids = self.audio_manager.active_source_ids();
        AudioSnapshot {
            level: primary_audio.level,
            bass: primary_audio.bass(),
            mid: primary_audio.mid(),
            treble: primary_audio.treble(),
            bpm: primary_audio.bpm,
            beat_phase: primary_audio.beat_phase(),
            enabled: self.audio_manager.has_active_source(),
            devices: self
                .audio_manager
                .devices()
                .iter()
                .map(|d| AudioDeviceSnapshot {
                    id: d.id,
                    name: d.name.clone(),
                    active: active_ids.contains(&d.id),
                })
                .collect(),
            fft: primary_audio.fft.clone(),
            sample_rate: primary_audio.sample_rate,
        }
    }
}

// ── Modulation trait implementations ────────────────────────────────

impl ModulationCommands for VardaApp {
    fn add_lfo(&mut self, waveform: LFOWaveform, frequency: f32) -> String {
        let source = ModulationSource::LFO {
            waveform,
            frequency,
            phase: 0.0,
            amplitude: 1.0,
            bipolar: false,
        };
        self.mixer.modulation_mut().add_source(source)
    }

    fn add_audio_band(
        &mut self,
        preset: AudioBandPreset,
        source_id: Option<AudioSourceId>,
    ) -> String {
        let (freq_low, freq_high) = preset.freq_range();
        let source = ModulationSource::AudioBand {
            source_id,
            freq_low,
            freq_high,
            gain: 1.0,
            smoothing: 0.6,
            mode: crate::modulation::AudioReactMode::Direct,
            noise_gate: 0.1,
        };
        self.mixer.modulation_mut().add_source(source)
    }

    fn add_adsr(&mut self, attack: f32, decay: f32, sustain: f32, release: f32) -> String {
        let source = ModulationSource::adsr(attack, decay, sustain, release);
        self.mixer.modulation_mut().add_source(source)
    }

    fn add_step_sequencer(&mut self, num_steps: usize, rate: f32) -> String {
        let source = ModulationSource::step_sequencer(num_steps, rate);
        self.mixer.modulation_mut().add_source(source)
    }

    fn add_automation_lane(&mut self, target: &str, timebase: crate::timebase::Timebase) -> String {
        let modulation = self.mixer.modulation_mut();
        let uuid = modulation.add_source(ModulationSource::envelope(Vec::new()));
        modulation.set_timebase(&uuid, timebase);
        // Absolute is the whole point: a curve drawn to a value must produce
        // that value rather than depending on the saved fader position.
        modulation.assign_with_mode(
            target,
            &uuid,
            1.0,
            None,
            crate::modulation::AssignmentMode::Absolute,
        );
        uuid
    }

    fn set_envelope_breakpoints(
        &mut self,
        uuid: &str,
        breakpoints: Vec<crate::modulation::Breakpoint>,
    ) -> bool {
        self.mixer
            .modulation_mut()
            .set_envelope_breakpoints(uuid, breakpoints)
    }

    fn remove_modulation_source(&mut self, uuid: &str) {
        self.mixer.modulation_mut().remove_source(uuid);
    }

    fn assign_modulation(&mut self, target: &str, source_id: &str, amount: f32) {
        self.mixer
            .modulation_mut()
            .assign(target, source_id, amount, None);
    }

    fn clear_modulation(&mut self, target: &str) {
        self.mixer.modulation_mut().clear_assignments(target);
    }

    fn clear_modulation_source(&mut self, target: &str, source_id: &str) {
        self.mixer
            .modulation_mut()
            .clear_assignment_source(target, source_id);
    }
}

impl MacroCommands for VardaApp {
    fn add_macro(&mut self, kind: crate::macros::MacroKind) -> String {
        self.mixer.macros_mut().add_macro(kind)
    }

    fn remove_macro(&mut self, uuid: &str) {
        self.mixer.macros_mut().remove_macro(uuid);
    }

    fn rename_macro(&mut self, uuid: &str, name: &str) {
        if let Some(m) = self.mixer.macros_mut().find_mut(uuid) {
            m.name = name.to_string();
        }
    }

    fn set_macro_kind(&mut self, uuid: &str, kind: crate::macros::MacroKind) {
        if let Some(m) = self.mixer.macros_mut().find_mut(uuid) {
            m.set_kind(kind);
        }
    }

    fn set_macro_value(&mut self, uuid: &str, value: f32) {
        // Route through the shared param router so the fan-out (and any global
        // trigger actions, drained in process_inputs) behave identically to a
        // MIDI/OSC-driven `macro/<uuid>/value`.
        let path = format!("macro/{uuid}/value");
        if let Err(e) = crate::param_router::apply_param_by_path(&mut self.mixer, &path, value) {
            log::debug!("set_macro_value {uuid}: {e}");
        }
    }

    fn add_macro_target(&mut self, uuid: &str, path: &str) {
        if path == "macro" || path.starts_with("macro/") {
            log::warn!("refusing macro target on macro path '{path}' (loop prevention)");
            return;
        }
        if let Some(m) = self.mixer.macros_mut().find_mut(uuid) {
            m.targets.push(crate::macros::MacroTarget::new(path));
        }
    }

    fn remove_macro_target(&mut self, uuid: &str, target_idx: usize) {
        if let Some(m) = self.mixer.macros_mut().find_mut(uuid) {
            if target_idx < m.targets.len() {
                m.targets.remove(target_idx);
            }
        }
    }

    fn update_macro_target(
        &mut self,
        uuid: &str,
        target_idx: usize,
        min: f32,
        max: f32,
        curve: crate::macros::MacroCurve,
        invert: bool,
    ) {
        if let Some(m) = self.mixer.macros_mut().find_mut(uuid) {
            if let Some(t) = m.targets.get_mut(target_idx) {
                t.min = min;
                t.max = max;
                t.curve = curve;
                t.invert = invert;
            }
        }
    }

    fn set_macro_button_behavior(&mut self, uuid: &str, behavior: crate::macros::ButtonBehavior) {
        if let Some(m) = self.mixer.macros_mut().find_mut(uuid) {
            match &mut m.button {
                Some(spec) => spec.behavior = behavior,
                None => {
                    m.button = Some(crate::macros::ButtonSpec {
                        behavior,
                        trigger: Vec::new(),
                    });
                }
            }
        }
    }

    fn set_macro_triggers(&mut self, uuid: &str, actions: Vec<crate::macros::TriggerAction>) {
        if let Some(m) = self.mixer.macros_mut().find_mut(uuid) {
            match &mut m.button {
                Some(spec) => spec.trigger = actions,
                None => {
                    m.button = Some(crate::macros::ButtonSpec {
                        behavior: crate::macros::ButtonBehavior::Trigger,
                        trigger: actions,
                    });
                }
            }
        }
    }
}

impl MacroQueries for VardaApp {
    fn macro_snapshot(&self) -> Vec<crate::macros::Macro> {
        self.mixer.macros().macros().to_vec()
    }
}

impl ModulationQueries for VardaApp {
    fn modulation_snapshot(&self) -> ModulationSnapshot {
        let m = &self.mixer;
        let sources = m
            .modulation()
            .sources
            .iter()
            .map(|entry| {
                let snapshot = match &entry.source {
                    ModulationSource::LFO {
                        waveform,
                        frequency,
                        phase,
                        amplitude,
                        bipolar,
                    } => ModulationSourceSnapshot::LFO {
                        waveform: *waveform,
                        frequency: *frequency,
                        phase: *phase,
                        amplitude: *amplitude,
                        bipolar: *bipolar,
                    },
                    ModulationSource::AudioBand {
                        source_id,
                        freq_low,
                        freq_high,
                        gain,
                        smoothing,
                        mode,
                        noise_gate,
                    } => ModulationSourceSnapshot::Audio {
                        source_id: *source_id,
                        freq_low: *freq_low,
                        freq_high: *freq_high,
                        gain: *gain,
                        smoothing: *smoothing,
                        mode: *mode,
                        noise_gate: *noise_gate,
                    },
                    ModulationSource::ADSR {
                        attack,
                        decay,
                        sustain,
                        release,
                        stage,
                        ..
                    } => ModulationSourceSnapshot::ADSR {
                        attack: *attack,
                        decay: *decay,
                        sustain: *sustain,
                        release: *release,
                        stage: *stage,
                    },
                    ModulationSource::StepSequencer {
                        steps,
                        rate,
                        interpolation,
                        bipolar,
                    } => ModulationSourceSnapshot::StepSequencer {
                        steps: steps.clone(),
                        rate: *rate,
                        interpolation: *interpolation,
                        bipolar: *bipolar,
                    },
                    ModulationSource::Analyzer {
                        deck_id,
                        analyzer_type,
                        output_name,
                        smoothing,
                    } => ModulationSourceSnapshot::Analyzer {
                        deck_id: deck_id.clone(),
                        analyzer_type: analyzer_type.clone(),
                        output_name: output_name.clone(),
                        smoothing: *smoothing,
                    },
                    ModulationSource::Envelope { breakpoints, .. } => {
                        ModulationSourceSnapshot::Envelope {
                            breakpoints: breakpoints.clone(),
                        }
                    }
                };
                ModulationSourceSnapshotEntry {
                    uuid: entry.uuid.clone(),
                    source: snapshot,
                    timebase: entry.timebase,
                }
            })
            .collect();
        let current_values: std::collections::HashMap<String, f32> = m
            .modulation()
            .sources
            .iter()
            .enumerate()
            .map(|(i, entry)| {
                (
                    entry.uuid.clone(),
                    m.modulation()
                        .current_values()
                        .get(i)
                        .copied()
                        .unwrap_or(0.0),
                )
            })
            .collect();
        let assignments = m
            .modulation()
            .assignments
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    v.iter()
                        .map(|pm| ModulationAssignmentSnapshot {
                            source_id: pm.source_id.clone(),
                            amount: pm.amount,
                        })
                        .collect(),
                )
            })
            .collect();
        ModulationSnapshot {
            sources,
            current_values,
            assignments,
        }
    }
}

// ── Output trait implementations ────────────────────────────────────

impl OutputCommands for VardaApp {
    fn request_create_output(&mut self) {
        self.output
            .pending_output_creates
            .push(crate::scene::OutputConfig::default_windowed());
    }

    fn close_output(&mut self, output_uuid: &str) -> Result<()> {
        let idx = self.resolve_output(output_uuid)?;
        let name = self.output.outputs[idx].name().to_string();
        // Stop active subprocess before removing to release ports/resources,
        // and its sound subscription, which the capture would go on feeding.
        let mut passthrough = None;
        if let crate::renderer::context::UnifiedOutput::Headless(h) = &mut self.output.outputs[idx]
        {
            if let Some(mut sub) = h.subprocess.take() {
                sub.stop();
            }
            passthrough = h.audio_pcm.take();
        }
        if let Some(pass) = passthrough {
            pass.release(&mut self.audio_manager);
        }
        let removed = self.output.outputs.remove(idx);
        if let crate::renderer::context::UnifiedOutput::Window(w) = removed {
            self.output.put_over_controls.forget(&w.uuid);
            w.destroy();
        }
        log::info!("Closed output '{name}'");
        Ok(())
    }

    fn set_output_display(&mut self, output_uuid: &str, monitor_name: &str) -> Result<()> {
        let idx = self.resolve_output(output_uuid)?;
        let Some((mi, handle)) = super::monitors::find(&self.output.cached_monitors, monitor_name)
            .map(|(mi, h)| (mi, h.clone()))
        else {
            anyhow::bail!("No monitor named '{monitor_name}'");
        };
        if let crate::renderer::context::UnifiedOutput::Window(output) =
            &mut self.output.outputs[idx]
        {
            let target = crate::renderer::context::OutputTarget::Display {
                name: monitor_name.to_string(),
                monitor_index: mi,
            };
            output.set_target(target, Some(handle));
            let uuid = output.uuid.clone();
            self.screen_chosen_for(&uuid, monitor_name);
        }
        Ok(())
    }
}

impl OutputQueries for VardaApp {
    fn output_snapshot(&self) -> OutputSnapshot {
        OutputSnapshot {
            windows: self
                .output
                .outputs
                .iter()
                .map(|o| {
                    use crate::renderer::context::{OutputTarget, UnifiedOutput};
                    let assignments = match o {
                        UnifiedOutput::Window(w) => &w.surface_assignments,
                        UnifiedOutput::Headless(h) => &h.surface_assignments,
                    };
                    let surface_assignments = assignments
                        .iter()
                        .map(|a| {
                            let surface_name = self
                                .output
                                .surface_manager
                                .find_by_uuid(&a.surface_uuid).map_or_else(|| format!("Surface {}", a.surface_uuid), |(_, s)| s.name.clone());
                            SurfaceAssignmentSnapshot {
                                surface_uuid: a.surface_uuid.clone(),
                                surface_name,
                                enabled: a.enabled,
                            }
                        })
                        .collect();
                    let (target, target_label, is_on_display, is_active, calibration_mode, audio_passthrough, delivery) =
                        match o {
                            // The configured target, so a client that writes it back
                            // keeps a waiting output waiting; `is_on_display` says
                            // whether it has actually got there.
                            UnifiedOutput::Window(w) => (
                                w.configured_target(),
                                w.target_label(),
                                matches!(w.target, OutputTarget::Display { .. }),
                                false,
                                w.calibration_mode,
                                None,
                                None,
                            ),
                            UnifiedOutput::Headless(h) => {
                                let audio =
                                    h.audio_pcm.as_ref().map(|p| AudioPassthroughSnapshot {
                                        device: p.label.clone(),
                                        frames_written: h
                                            .subprocess
                                            .as_deref()
                                            .and_then(super::super::internal::renderer::subprocess::FfmpegSubprocess::audio_frames_written)
                                            .unwrap_or(0),
                                        frames_dropped: p
                                            .dropped
                                            .load(std::sync::atomic::Ordering::Relaxed),
                                    });
                                let delivery = h.subprocess.as_deref().map(|sub| {
                                    DeliveryHealthSnapshot {
                                        frames_written: sub.frames_written(),
                                        frames_dropped: sub.frames_dropped(),
                                        frames_padded: sub.frames_padded(),
                                    }
                                });
                                (
                                    h.target.clone(),
                                    h.target.to_string(),
                                    false,
                                    h.active,
                                    h.calibration_mode,
                                    audio,
                                    delivery,
                                )
                            }
                        };
                    OutputWindowSnapshot {
                        uuid: o.uuid().to_string(),
                        name: o.name().to_string(),
                        target_label,
                        target,
                        is_on_display,
                        is_active,
                        surface_assignments,
                        calibration_mode,
                        presentation_request: o.presentation_request(),
                        resolved_presentation: o.resolved_presentation().clone(),
                        audio_passthrough,
                        delivery,
                        source: o.source().cloned(),
                        led: o.led().cloned(),
                    }
                })
                .collect(),
            surfaces: self
                .output
                .surface_manager
                .surfaces
                .iter()
                .map(|s| SurfaceSnapshot {
                    uuid: s.uuid.clone(),
                    name: s.name.clone(),
                    vertices: s.vertices.clone(),
                    extra_contours: s.extra_contours.clone(),
                    source: s.source.clone(),
                    content_mapping: s.content_mapping,
                    output_type: s.output_type,
                    circle_hint: s.circle_hint,
                    warp: s.effective_warp(),
                    warp_bound: s.warp_bound,
                    path: s.path.clone(),
                    holes: s.holes.clone(),
                    hole_contours: s.hole_contours.clone(),
                })
                .collect(),
            monitors: {
                let keys: Vec<String> =
                    self.output.cached_monitors.iter().map(|(n, _)| n.clone()).collect();
                let sizes: Vec<(u32, u32)> = (0..keys.len())
                    .map(|i| {
                        let size = self.output.monitor_sizes.get(i).copied().unwrap_or_default();
                        (size.width, size.height)
                    })
                    .collect();
                let facts = &self.output.screen_facts;
                let labels =
                    super::screens::labels(&keys, facts, &self.output.screen_names, &sizes);
                let main = crate::presentation::screens::main_display();
                keys.into_iter()
                    .zip(labels)
                    .enumerate()
                    .map(|(i, (name, label))| {
                        let fact = facts.get(i);
                        MonitorSnapshot {
                            name,
                            index: i,
                            width: sizes[i].0,
                            height: sizes[i].1,
                            label,
                            model: fact.and_then(|f| f.model.clone()),
                            given_name: fact
                                .and_then(|f| self.output.screen_names.get(&f.identity))
                                .map(str::to_string),
                            refresh_hz: fact.and_then(|f| f.refresh_hz),
                            identity: fact.map(|f| f.identity.clone()).unwrap_or_default(),
                            main: fact
                                .and_then(|f| f.display_id)
                                .is_some_and(|d| Some(d) == main),
                        }
                    })
                    .collect()
            },
        }
    }
}

// ── MixerQueries ────────────────────────────────────────────────────

impl MixerQueries for VardaApp {
    fn mixer_snapshot(&self) -> MixerSnapshot {
        crate::app::snapshot::build_mixer_snapshot(self)
    }
}

// ── SurfaceCommands / SurfaceQueries ────────────────────────────────

impl SurfaceCommands for VardaApp {
    fn add_surface(&mut self, name: &str, source: OutputSource) -> String {
        let uuid = self
            .output
            .surface_manager
            .add_surface(name.to_string(), source);
        log::info!("Added surface '{name}' (uuid {uuid})");
        uuid
    }

    fn add_polygon_surface(
        &mut self,
        name: &str,
        vertices: &[[f32; 2]],
        source: OutputSource,
    ) -> String {
        let uuid = self.output.surface_manager.add_polygon_surface(
            name.to_string(),
            vertices.to_vec(),
            source,
        );
        log::info!(
            "Added polygon surface '{}' with {} vertices (uuid {})",
            name,
            vertices.len(),
            uuid
        );
        uuid
    }

    fn add_circle_surface(
        &mut self,
        name: &str,
        center: [f32; 2],
        radius: f32,
        sides: u32,
        aspect_ratio: f32,
        source: OutputSource,
    ) -> String {
        let hint = crate::surface::CircleHint {
            center,
            radius,
            sides,
            aspect_ratio,
        };
        let uuid = self
            .output
            .surface_manager
            .add_circle_surface(name.to_string(), hint, source);
        log::info!("Added circle surface '{name}' (uuid {uuid})");
        uuid
    }

    fn remove_surface(&mut self, uuid: &str) {
        self.output.surface_manager.remove_surface(uuid);
    }

    fn set_surface_source(&mut self, uuid: &str, source: OutputSource) {
        if let Some((_, surface)) = self.output.surface_manager.find_by_uuid_mut(uuid) {
            surface.source = source;
        }
    }

    fn set_surface_output_type(&mut self, uuid: &str, output_type: SurfaceOutputType) {
        if let Some((_, surface)) = self.output.surface_manager.find_by_uuid_mut(uuid) {
            surface.output_type = output_type;
        }
    }

    fn set_surface_content_mapping(&mut self, uuid: &str, mapping: ContentMapping) {
        if let Some((_, surface)) = self.output.surface_manager.find_by_uuid_mut(uuid) {
            surface.content_mapping = mapping;
        }
    }

    fn rename_surface(&mut self, uuid: &str, name: &str) {
        if let Some((_, surface)) = self.output.surface_manager.find_by_uuid_mut(uuid) {
            surface.name = name.to_string();
        }
    }

    fn assign_surface_to_output(&mut self, output_uuid: &str, surface_uuid: &str) {
        if let Some(output) = self
            .output
            .outputs
            .iter_mut()
            .find(|o| o.uuid() == output_uuid)
        {
            let assignments = output.surface_assignments_mut();
            // Warp lives on the surface now — the assignment is membership only.
            if !assignments.iter().any(|a| a.surface_uuid == surface_uuid)
                && self
                    .output
                    .surface_manager
                    .find_by_uuid(surface_uuid)
                    .is_some()
            {
                assignments.push(crate::renderer::context::SurfaceAssignment {
                    surface_uuid: surface_uuid.to_string(),
                    enabled: true,
                    overlap_zones: crate::renderer::edge_blend::SurfaceOverlapZones::default(),
                });
            }
        }
    }

    fn unassign_surface_from_output(&mut self, output_uuid: &str, surface_uuid: &str) {
        if let Some(output) = self
            .output
            .outputs
            .iter_mut()
            .find(|o| o.uuid() == output_uuid)
        {
            output
                .surface_assignments_mut()
                .retain(|a| a.surface_uuid != surface_uuid);
        }
    }
}

impl DetectCommands for VardaApp {
    fn detect_from_image(
        &self,
        image_data: &[u8],
        params: &crate::surface::detect::DetectionParams,
    ) -> Result<crate::surface::detect::DetectionResult, crate::surface::import::ImportError> {
        crate::surface::import::detect_from_image(image_data, params)
    }

    fn detect_from_svg(
        &self,
        svg_data: &[u8],
    ) -> Result<crate::surface::detect::DetectionResult, crate::surface::import::ImportError> {
        crate::surface::import::detect_from_svg(svg_data)
    }

    fn detect_from_dxf(
        &self,
        dxf_data: &[u8],
    ) -> Result<crate::surface::detect::DetectionResult, crate::surface::import::ImportError> {
        crate::surface::import::detect_from_dxf(dxf_data)
    }

    fn detect_from_camera(
        &mut self,
        camera_id: CameraId,
        params: &crate::surface::detect::DetectionParams,
    ) -> Result<crate::surface::detect::DetectionResult, crate::surface::import::ImportError> {
        // If camera isn't active yet, open it temporarily for the snapshot.
        let was_inactive = !self.camera_manager.is_active(camera_id);
        if was_inactive {
            self.camera_manager
                .open_camera(camera_id, &self.context.device, None)
                .map_err(|e| {
                    crate::surface::import::ImportError::ImageLoad(format!(
                        "Failed to open camera {camera_id}: {e}"
                    ))
                })?;
        }

        // Spin-wait for a frame (capture thread needs time to produce one).
        // Budget: up to 500ms in 10ms increments.
        let mut frame = None;
        for _ in 0..50 {
            if let Some(f) = self.camera_manager.snapshot_frame(camera_id) {
                frame = Some(f);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // Release the camera if we opened it just for this snapshot.
        if was_inactive {
            self.camera_manager.release_camera(camera_id);
        }

        let (rgba, w, h) = frame.ok_or_else(|| {
            crate::surface::import::ImportError::ImageLoad(format!(
                "No frame received from camera {camera_id} within timeout"
            ))
        })?;
        crate::surface::import::detect_from_rgba(&rgba, w, h, params)
    }

    fn confirm_detected_contours(
        &mut self,
        contours: &[crate::surface::detect::DetectedContour],
    ) -> Vec<String> {
        let mut uuids = Vec::with_capacity(contours.len());
        for contour in contours {
            let uuid = if contour.is_circular {
                if let Some((center, radius)) = contour.circle_fit {
                    let hint = crate::surface::CircleHint {
                        center,
                        radius,
                        sides: 32,
                        aspect_ratio: 1.0,
                    };
                    self.output.surface_manager.add_circle_surface(
                        contour.suggested_name.clone(),
                        hint,
                        OutputSource::Master,
                    )
                } else {
                    self.output.surface_manager.add_polygon_surface(
                        contour.suggested_name.clone(),
                        contour.vertices.clone(),
                        OutputSource::Master,
                    )
                }
            } else if let Some(path) = contour.path.as_ref().filter(|p| p.has_cubic()) {
                // SVG import captured curvature: create an editable curve surface.
                self.output.surface_manager.add_path_surface(
                    contour.suggested_name.clone(),
                    path.clone(),
                    OutputSource::Master,
                )
            } else {
                self.output.surface_manager.add_polygon_surface(
                    contour.suggested_name.clone(),
                    contour.vertices.clone(),
                    OutputSource::Master,
                )
            };
            log::info!(
                "Created surface '{}' from detection (uuid {})",
                contour.suggested_name,
                uuid
            );
            uuids.push(uuid);
        }
        uuids
    }
}

impl SurfaceQueries for VardaApp {
    fn surface_snapshot(&self) -> Vec<SurfaceSnapshot> {
        self.output
            .surface_manager
            .surfaces
            .iter()
            .map(|s| SurfaceSnapshot {
                uuid: s.uuid.clone(),
                name: s.name.clone(),
                vertices: s.vertices.clone(),
                extra_contours: s.extra_contours.clone(),
                source: s.source.clone(),
                content_mapping: s.content_mapping,
                output_type: s.output_type,
                circle_hint: s.circle_hint,
                warp: s.effective_warp(),
                warp_bound: s.warp_bound,
                path: s.path.clone(),
                holes: s.holes.clone(),
                hole_contours: s.hole_contours.clone(),
            })
            .collect()
    }
}

// ── Analyzer trait implementations ──────────────────────────────────

impl AnalyzerQueries for VardaApp {
    fn available_analyzers(&self) -> Vec<AnalyzerTypeInfo> {
        self.analyzer_registry
            .available_types()
            .into_iter()
            .filter_map(|t| {
                let schema = self.analyzer_registry.schema_for(t)?;
                Some(AnalyzerTypeInfo {
                    analyzer_type: t.to_owned(),
                    scalar_outputs: schema
                        .scalars
                        .iter()
                        .map(|s| AnalyzerScalarInfo {
                            name: s.name.clone(),
                            description: s.description.clone(),
                            range: s.range,
                            default_smoothing: s.default_smoothing,
                        })
                        .collect(),
                    texture_outputs: schema.textures.iter().map(|t| t.name.clone()).collect(),
                })
            })
            .collect()
    }

    fn is_analyzer_running(&self, deck_id: &str, analyzer_type: &str) -> bool {
        if let Some((ch, dk)) = self.mixer.find_deck_by_uuid(deck_id) {
            self.mixer
                .channel(ch)
                .and_then(|c| c.decks.get(dk))
                .and_then(|slot| slot.deck.analyzers.latest_snapshot(analyzer_type))
                .is_some()
        } else {
            false
        }
    }
}

impl AnalyzerCommands for VardaApp {
    fn request_analyzer(
        &mut self,
        deck_id: &str,
        analyzer_type: &str,
        options: &serde_json::Value,
    ) -> anyhow::Result<()> {
        let (ch, dk) = self
            .mixer
            .find_deck_by_uuid(deck_id)
            .ok_or_else(|| anyhow::anyhow!("Deck '{deck_id}' not found"))?;
        let slot = self
            .mixer
            .channel_mut(ch)
            .and_then(|c| c.decks.get_mut(dk))
            .ok_or_else(|| anyhow::anyhow!("Deck slot not accessible"))?;
        slot.deck
            .analyzers
            .request(analyzer_type, &self.analyzer_registry, options)
            .ok_or_else(|| anyhow::anyhow!("Failed to start analyzer '{analyzer_type}'"))?;
        Ok(())
    }

    fn release_analyzer(&mut self, deck_id: &str, analyzer_type: &str) {
        if let Some((ch, dk)) = self.mixer.find_deck_by_uuid(deck_id) {
            if let Some(slot) = self.mixer.channel_mut(ch).and_then(|c| c.decks.get_mut(dk)) {
                slot.deck.analyzers.release(analyzer_type);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A setting goes from one frame to another when it is of the kind the
    /// other has — and a saved choice or switch that came back a plain
    /// number (a frame whose shader was not there) goes on as one.
    #[test]
    fn a_frames_setting_goes_on_another_of_its_kind() {
        let colour = ParamValue::Color([0.0, 1.0, 0.0, 1.0]);
        assert!(goes_on(&ParamValue::Float(0.86), &ParamValue::Float(0.7)));
        assert!(goes_on(&ParamValue::Long(0), &ParamValue::Long(3)));
        assert!(goes_on(&ParamValue::Long(0), &ParamValue::Float(3.0)), "a saved choice");
        assert!(goes_on(&ParamValue::Bool(false), &ParamValue::Float(1.0)), "a saved switch");
        assert!(goes_on(&ParamValue::Bool(false), &ParamValue::Bool(true)));
        assert!(goes_on(&colour, &colour));
        assert!(!goes_on(&ParamValue::Float(0.5), &colour), "no colour for a number");
        assert!(!goes_on(&colour, &ParamValue::Float(0.5)), "no number for a colour");
        assert!(!goes_on(&ParamValue::Float(0.5), &ParamValue::Long(2)), "no choice for a size");
    }

    fn headless_app() -> Option<super::super::VardaApp> {
        let gpu = crate::renderer::context::GpuContext::new_headless().ok()?;
        let config = crate::testing::headless_config();
        super::super::VardaApp::new(gpu, &config).ok()
    }

    /// A camera that takes the OS 600 ms to start, then captures until told
    /// to stop.
    fn slow_to_start(
        _: &crate::camera::CameraDeviceInfo,
        _: Option<crate::camera::CameraMode>,
        _: &std::sync::Arc<crate::camera::Sink>,
        stop: &std::sync::atomic::AtomicBool,
        opened: &std::sync::mpsc::Sender<Result<crate::camera::CameraMode>>,
    ) {
        std::thread::sleep(std::time::Duration::from_millis(600));
        let _ = opened.send(Ok(crate::camera::CameraMode {
            width: 64,
            height: 36,
            fps: 60,
        }));
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// A camera input added in a show takes its camera when the OS has
    /// started it, the show going on meanwhile: it waited for it, every
    /// output still for as long as that took.
    #[test]
    fn a_camera_slow_to_start_never_holds_up_the_show() {
        let Some(mut app) = headless_app() else {
            return;
        };
        app.camera_manager =
            crate::camera::CameraManager::with_devices(&[("a", "ATEM")], slow_to_start);
        let id = app.camera_manager.devices()[0].id;
        let channel = channel_uuid(&app, 0);
        let asked = std::time::Instant::now();
        let uuid = app.add_camera_deck(&channel, id, None).expect("added");
        let took = asked.elapsed();
        assert!(
            took < std::time::Duration::from_millis(300),
            "the show waited {took:?}"
        );
        let deck = |app: &super::super::VardaApp| {
            let (ch, dk) = app.mixer.find_deck_by_uuid(&uuid).expect("the input");
            app.mixer.channels()[ch].decks[dk].deck.camera_id()
        };
        assert_eq!(deck(&app), Some(crate::camera::UNBOUND_CAMERA), "waits");
        let start = std::time::Instant::now();
        while deck(&app) != Some(id) && start.elapsed() < std::time::Duration::from_secs(3) {
            let frame = std::time::Instant::now();
            app.reconcile_cameras();
            let took = frame.elapsed();
            assert!(
                took < std::time::Duration::from_millis(100),
                "a frame waited {took:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(deck(&app), Some(id), "shows its camera once it runs");
        assert!(app.camera_manager.is_active(id));
    }

    /// A camera's layer draws its picture from the code values the camera
    /// sent (see `CameraManager::coded_view`), as a captured screen's does:
    /// what it is drawn bigger or smaller from, made light after — beside
    /// its picture read as light, which everything else reads.
    #[test]
    fn a_cameras_layer_draws_its_picture_as_coded() {
        let Some(mut app) = headless_app() else {
            return;
        };
        app.camera_manager =
            crate::camera::CameraManager::with_devices(&[("a", "USB Capture HDMI")], slow_to_start);
        let id = app.camera_manager.devices()[0].id;
        let channel = channel_uuid(&app, 0);
        let uuid = app.add_camera_deck(&channel, id, None).expect("added");
        let views = |app: &super::super::VardaApp| {
            let (ch, dk) = app.mixer.find_deck_by_uuid(&uuid).expect("the input");
            let deck = &app.mixer.channels()[ch].decks[dk].deck;
            (
                deck.external_source_view.clone(),
                deck.external_source_coded_view.clone(),
            )
        };
        app.render_mixer_frame();
        assert_eq!(views(&app), (None, None), "waiting for its camera: nothing yet");
        let start = std::time::Instant::now();
        while !app.camera_manager.is_active(id)
            && start.elapsed() < std::time::Duration::from_secs(3)
        {
            app.reconcile_cameras();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        app.reconcile_cameras();
        app.render_mixer_frame();
        let (light, coded) = views(&app);
        assert!(light.is_some(), "its picture");
        assert!(coded.is_some(), "and its code values");
        assert_eq!(coded.as_ref(), app.camera_manager.coded_view(id));
        assert_ne!(coded, light, "another view of it");
    }

    /// A page of fine lines as a laptop sends one, 1920×1080, its code
    /// values: 1-px black columns every eighth (top quarter), black and
    /// white columns in turn (second), 1-px black rows every eighth
    /// (third), 2-px black columns every eighth (last).
    fn fine_page(x: u32, y: u32) -> u8 {
        let black = match y / 270 {
            0 => x % 8 == 4,
            1 => x.is_multiple_of(2),
            2 => y % 8 == 4,
            _ => x % 8 == 4 || x % 8 == 5,
        };
        if black {
            0
        } else {
            255
        }
    }

    /// A page of soft things, 1920×1080, its code values: greys in no
    /// order, every pixel another (top half) — and slopes across with a
    /// soft-edged dark bar every 64 pixels, as smoothed text and a camera's
    /// picture have them (bottom half).
    fn soft_page(x: u32, y: u32) -> u8 {
        if y < 540 {
            let mixed = x.wrapping_mul(0x9e37_79b9) ^ y.wrapping_mul(0x85eb_ca6b);
            let h = mixed.wrapping_mul(0xc2b2_ae35);
            (h >> 24) as u8
        } else {
            let slope = x * 255 / 1919;
            let bar = match x % 64 {
                30 | 33 => 2,
                31 | 32 => 4,
                _ => 0,
            };
            (slope * (4 - bar) / 4) as u8
        }
    }

    type Page = fn(u32, u32) -> u8;

    /// A capture box at 1920×1080 sending the fine page.
    fn sends_the_fine_page(
        device: &crate::camera::CameraDeviceInfo,
        mode: Option<crate::camera::CameraMode>,
        sink: &std::sync::Arc<crate::camera::Sink>,
        stop: &std::sync::atomic::AtomicBool,
        opened: &std::sync::mpsc::Sender<Result<crate::camera::CameraMode>>,
    ) {
        sends(fine_page, device, mode, sink, stop, opened);
    }

    /// The same sending the soft page.
    fn sends_the_soft_page(
        device: &crate::camera::CameraDeviceInfo,
        mode: Option<crate::camera::CameraMode>,
        sink: &std::sync::Arc<crate::camera::Sink>,
        stop: &std::sync::atomic::AtomicBool,
        opened: &std::sync::mpsc::Sender<Result<crate::camera::CameraMode>>,
    ) {
        sends(soft_page, device, mode, sink, stop, opened);
    }

    fn sends(
        page: Page,
        _: &crate::camera::CameraDeviceInfo,
        _: Option<crate::camera::CameraMode>,
        sink: &std::sync::Arc<crate::camera::Sink>,
        stop: &std::sync::atomic::AtomicBool,
        opened: &std::sync::mpsc::Sender<Result<crate::camera::CameraMode>>,
    ) {
        let _ = opened.send(Ok(crate::camera::CameraMode {
            width: 1920,
            height: 1080,
            fps: 60,
        }));
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            let mut data = sink.buffer();
            data.clear();
            for y in 0..1080 {
                for x in 0..1920 {
                    let v = page(x, y);
                    data.extend_from_slice(&[v, v, v, 255]);
                }
            }
            sink.put(
                crate::camera::Frame {
                    data,
                    width: 1920,
                    height: 1080,
                    planes: None,
                },
                crate::host_clock::host_seconds(),
            );
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
    }

    /// A page from a 1920×1080 capture box (`camera` sends it), its layer
    /// filling a 3840×2160 show, as a screen half the show's size shows it
    /// — a laptop on a 1080 confidence screen: `(x, y, shown)` for every
    /// pixel of the screen. `through_a_tap`: what is on air is another
    /// input, showing the capture box's input through a tap that fills it
    /// (KJ's "sufler", which shows his "Magewell" so).
    fn a_page_on_a_half_size_screen(
        app: &mut super::super::VardaApp,
        camera: crate::camera::RunCamera,
        through_a_tap: bool,
    ) -> Vec<(u32, u32, u8)> {
        use crate::engine::value::led::{LedFit, LedLayout, LedScreen};
        use crate::engine::{CommandResult, EngineCommand};
        use crate::renderer::context::{OutputSource, OutputTarget, UnifiedOutput};
        let send = |app: &mut super::super::VardaApp, cmd: EngineCommand| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            app.command_sender().send((cmd, Some(tx))).unwrap();
            crate::testing::reply_of(app, rx)
        };
        send(
            app,
            EngineCommand::SetRenderResolution {
                width: 3840,
                height: 2160,
            },
        );
        app.camera_manager = crate::camera::CameraManager::with_devices(
            &[("a", "USB Capture HDMI")],
            camera,
        );
        let id = app.camera_manager.devices()[0].id;
        let channel = channel_uuid(app, 0);
        app.add_camera_deck(&channel, id, None).expect("added");
        if through_a_tap {
            let r = send(
                app,
                EngineCommand::AddTapDeck {
                    channel_uuid: channel_uuid(app, 1),
                    source: crate::scene::TapSourceConfig::Channel { uuid: channel },
                },
            );
            assert!(matches!(r, CommandResult::OkWithId { .. }), "{r:?}");
            send(app, EngineCommand::SetCrossfader(1.0));
        } else {
            send(app, EngineCommand::SetCrossfader(0.0));
        }
        let r = send(
            app,
            EngineCommand::CreateHeadlessOutput {
                target: OutputTarget::NdiSend {
                    sender_name: "Screen".into(),
                },
            },
        );
        assert!(matches!(r, CommandResult::Ok), "{r:?}");
        let out = app.build_engine_state().outputs.windows.last().unwrap().uuid.clone();
        send(
            app,
            EngineCommand::StartOutput {
                output_uuid: out.clone(),
            },
        );
        let layout = LedLayout {
            feed: [3840, 2160],
            screens: vec![LedScreen {
                fit: LedFit::Fit,
                ..LedScreen::new("Confidence", [1920, 1080], [0, 0], OutputSource::Master)
            }],
            test_card: false,
        };
        let r = send(
            app,
            EngineCommand::SetOutputLed {
                output_uuid: out.clone(),
                layout: Some(layout),
            },
        );
        assert!(matches!(r, CommandResult::Ok), "{r:?}");
        let start = std::time::Instant::now();
        while !app.camera_manager.is_active(id)
            && start.elapsed() < std::time::Duration::from_secs(5)
        {
            app.reconcile_cameras();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        for _ in 0..12 {
            app.reconcile_cameras();
            app.render_mixer_frame();
            app.render_outputs();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let tex = app
            .outputs_ref()
            .iter()
            .find_map(|o| match o {
                UnifiedOutput::Headless(h) if h.uuid == out => Some(&h.texture),
                _ => None,
            })
            .expect("the output");
        let ctx = app.gpu_context();
        let (w, h) = (tex.width(), tex.height());
        let padded = (w * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let buffer = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("the screen read back"),
            size: u64::from(padded) * u64::from(h),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        ctx.submit([encoder.finish()]);
        buffer.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        let _ = ctx.device.poll(wgpu::PollType::wait_indefinitely());
        let data = buffer.slice(..).get_mapped_range().unwrap();
        let mut shown = Vec::with_capacity(1920 * 1080);
        for y in 0..1080 {
            for x in 0..1920 {
                shown.push((x, y, data[(y * padded + x * 4) as usize]));
            }
        }
        shown
    }

    /// A laptop's 1920×1080 picture through a capture box, filling a
    /// 3840×2160 show, is on a 1920×1080 screen of that show the picture
    /// the laptop sent, pixel for pixel — fine lines and soft slopes alike:
    /// drawn at twice its size each of its pixels is shared among four of
    /// the show's (`sample_twice`), and the screen takes each four back as
    /// their average. Drawn bigger by the bicubic, a one-pixel black line
    /// on white came back 53 of 255 between two pixels of 228, and more
    /// than half the fine page's pixels were not what was sent (KJ, 3 Dec
    /// 2026: his laptop softer on Nida's 1080 screens than straight into
    /// the screen).
    #[test]
    fn a_1080_page_in_a_4k_show_is_on_a_1080_screen_as_it_was_sent() {
        let pages: [(&str, Page, crate::camera::RunCamera, bool); 3] = [
            ("the fine page", fine_page, sends_the_fine_page, false),
            ("the soft page", soft_page, sends_the_soft_page, false),
            ("the soft page through a tap", soft_page, sends_the_soft_page, true),
        ];
        for (what, page, sent, through_a_tap) in pages {
            let Some(mut app) = headless_app() else {
                return;
            };
            let shown = a_page_on_a_half_size_screen(&mut app, sent, through_a_tap);
            assert_eq!(shown.len(), 1920 * 1080);
            // (The picture's outermost pixels have no neighbour beyond
            // them, as before.)
            let mut worst = (0u8, 0, 0, 0u8, 0u8);
            for &(x, y, got) in &shown {
                if !(2..1918).contains(&x) || !(2..1078).contains(&y) {
                    continue;
                }
                let want = page(x, y);
                if got.abs_diff(want) > worst.0 {
                    worst = (got.abs_diff(want), x, y, got, want);
                }
            }
            assert!(
                worst.0 <= 1,
                "{what}: the screen's pixel {},{} shows {}, the laptop sent {}",
                worst.1,
                worst.2,
                worst.3,
                worst.4
            );
        }
    }

    /// A camera started for a new layer opens at the format its other
    /// layers have, which the new layer takes.
    #[test]
    fn a_camera_started_for_a_new_layer_opens_at_its_layers_format() {
        let Some(mut app) = headless_app() else {
            return;
        };
        app.camera_manager =
            crate::camera::CameraManager::with_devices(&[("a", "ATEM")], slow_to_start);
        let id = app.camera_manager.devices()[0].id;
        let fifty = Some(crate::camera::CameraMode {
            width: 1920,
            height: 1080,
            fps: 50,
        });
        // A layer of the show, waiting for its camera at 50p.
        let mut waiting = crate::deck::Deck::new_from_camera(
            &app.context,
            crate::camera::UNBOUND_CAMERA,
            "ATEM",
            1920,
            1080,
            64,
            64,
        )
        .expect("a camera layer");
        waiting.camera_device = Some("a".into());
        waiting.camera_mode = fifty;
        app.mixer.channels_mut()[0].add_deck(waiting);
        let channel = channel_uuid(&app, 0);
        let added = app.add_camera_deck(&channel, id, None).expect("added");
        let (ch, dk) = app.mixer.find_deck_by_uuid(&added).expect("the layer");
        assert_eq!(app.mixer.channels()[ch].decks[dk].deck.camera_mode, fifty);
        assert_eq!(app.camera_manager.opening_mode(id), fifty);
    }

    /// A format chosen for a camera input still starting reaches its
    /// capture: it opens again at it as soon as it has started.
    #[test]
    fn a_format_chosen_while_the_camera_starts_reaches_it() {
        let Some(mut app) = headless_app() else {
            return;
        };
        app.camera_manager =
            crate::camera::CameraManager::with_devices(&[("a", "ATEM")], slow_to_start);
        let id = app.camera_manager.devices()[0].id;
        let channel = channel_uuid(&app, 0);
        let uuid = app.add_camera_deck(&channel, id, None).expect("added");
        assert!(app.camera_manager.is_opening(id), "still starting");
        let fifty = Some(crate::camera::CameraMode {
            width: 1920,
            height: 1080,
            fps: 50,
        });
        let set = crate::engine::EngineCommand::SetCameraMode {
            deck_uuid: uuid,
            mode: fifty,
        };
        assert!(matches!(
            app.execute_command(set),
            crate::engine::CommandResult::Ok
        ));
        assert_eq!(app.camera_manager.take_asked_mode(id), Some(fifty));
    }

    /// A camera layer added with its own sound has that sound in the mixer,
    /// as the layer's: switched with it (Audio Auto), named after the camera.
    #[test]
    fn a_camera_layer_added_with_its_sound_has_it_in_the_mixer() {
        let Some(mut app) = headless_app() else {
            return;
        };
        app.camera_manager =
            crate::camera::CameraManager::with_devices(&[("a", "ATEM")], slow_to_start);
        let id = app.camera_manager.devices()[0].id;
        let channel = channel_uuid(&app, 0);
        let added = app.execute_command(crate::engine::EngineCommand::AddCameraDeck {
            channel_uuid: channel,
            camera_id: id,
            mode: None,
            audio: Some(crate::engine::InputAudio {
                device: "Blackmagic Design".into(),
                left: 0,
                right: 1,
            }),
        });
        let crate::engine::CommandResult::OkWithId { uuid } = added else {
            panic!("expected the layer, got {added:?}");
        };
        let input = app
            .audio_mix
            .config()
            .inputs
            .iter()
            .find(|i| i.deck.as_deref() == Some(uuid.as_str()))
            .expect("its sound, as the layer's");
        assert_eq!(
            (input.device.as_str(), input.name.as_str()),
            ("Blackmagic Design", "ATEM")
        );
    }

    fn channel_uuid(app: &super::super::VardaApp, idx: usize) -> String {
        app.mixer_snapshot().channels[idx].uuid.clone()
    }

    // ── Depth-sensor preprocessor ────────────────────────────────────────────
    //
    // These need no hardware: without a Kinect attached (and on builds with the
    // `depth` feature compiled out) the manager enumerates nothing, which is
    // exactly the failure path being asserted. The release regression uses the
    // mock backend.

    #[test]
    fn depth_sensor_shader_fails_to_load_without_a_sensor() {
        let Some(mut app) = headless_app() else {
            return;
        };
        if !app.depth_manager.devices().is_empty() {
            // A real sensor is attached; this test asserts the absent case.
            return;
        }
        let ch0 = channel_uuid(&app, 0);
        let err = app
            .add_deck(&ch0, "liquid_light_depth")
            .expect_err("must not load without a depth sensor");
        let msg = err.to_string();
        assert!(
            msg.contains("depth sensor") && msg.contains("none detected"),
            "unhelpful message: {msg}"
        );
        // The load aborted, so no deck was left behind.
        assert_eq!(app.mixer_snapshot().channels[0].decks.len(), 0);
    }

    #[test]
    fn background_constructed_decks_are_finalized_too() {
        // Regression: the UI's background loader builds the `Deck` off-thread
        // and adds it straight to a channel, bypassing `add_deck`. A
        // `depth_sensor` shader dropped from the Library therefore skipped
        // acquisition entirely and rendered blank preprocessor textures with no
        // error. Both paths now share `finalize_new_deck`; this asserts it
        // rejects the same case `add_deck` does.
        let Some(mut app) = headless_app() else {
            return;
        };
        if !app.depth_manager.devices().is_empty() {
            return;
        }
        let shader = app
            .registry
            .generators()
            .iter()
            .find(|s| s.name() == "liquid_light_depth")
            .map(|s| (*s).clone())
            .expect("showcase shader is registered");
        let mut deck = Deck::new(&app.context, shader, 64, 64).expect("deck builds");
        let err = app
            .finalize_new_deck(&mut deck)
            .expect_err("must reject without a depth sensor");
        assert!(err.to_string().contains("none detected"), "{err}");
        assert!(deck.depth_prepro.is_none());
    }

    #[test]
    fn optional_preprocessor_shaders_still_load() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let ch0 = channel_uuid(&app, 0);
        // A plain generator with no PREPROCESSORS block must be unaffected by
        // the new required-preprocessor pre-flight.
        assert!(app.add_deck(&ch0, "liquid_light").is_ok());
    }

    #[test]
    fn removing_a_depth_deck_releases_the_sensor() {
        let Some(mut app) = headless_app() else {
            return;
        };
        // Two decks sharing one mock sensor: the session must survive the first
        // removal and be torn down by the second.
        app.depth_manager
            .open_mock(0, 32, 24, &app.context.device)
            .expect("open mock");
        app.depth_manager
            .open_mock(0, 32, 24, &app.context.device)
            .expect("share mock");
        assert_eq!(app.depth_manager.ref_count(0), 2);

        let ch0 = channel_uuid(&app, 0);
        let mut uuids = Vec::new();
        for _ in 0..2 {
            let deck =
                Deck::new_from_depth_sensor(&app.context, 0, "Mock Depth (#0)", 32, 24, 64, 64)
                    .expect("build depth deck");
            uuids.push(deck.uuid().to_string());
            let ch_idx = app.resolve_channel(&ch0).expect("channel");
            app.mixer
                .channel_mut(ch_idx)
                .expect("channel")
                .add_deck(deck);
        }

        app.remove_deck(&uuids[0]).expect("remove first");
        assert_eq!(
            app.depth_manager.ref_count(0),
            1,
            "one consumer left, session must stay open"
        );

        app.remove_deck(&uuids[1]).expect("remove second");
        assert!(
            !app.depth_manager.is_active(0),
            "last consumer removed — the capture session must be torn down"
        );
    }

    #[test]
    fn move_deck_same_channel_noop() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let ch0 = channel_uuid(&app, 0);
        let deck = app
            .add_solid_color_deck(&ch0, [1.0, 0.0, 0.0, 1.0])
            .unwrap();
        let result = app.move_deck(&deck, &ch0, None);
        assert!(result.is_ok());
        // Deck should still be in channel 0
        let snap = app.mixer_snapshot();
        assert_eq!(snap.channels[0].decks.len(), 1);
    }

    #[test]
    fn move_deck_unknown_deck_errors() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let ch0 = channel_uuid(&app, 0);
        assert!(app.move_deck("nosuchdk", &ch0, None).is_err());
    }

    #[test]
    fn move_deck_unknown_dst_channel_errors() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let ch0 = channel_uuid(&app, 0);
        let deck = app
            .add_solid_color_deck(&ch0, [1.0, 0.0, 0.0, 1.0])
            .unwrap();
        assert!(app.move_deck(&deck, "nosuchch", None).is_err());
        assert_eq!(app.mixer_snapshot().channels[0].decks.len(), 1);
    }

    #[test]
    fn move_deck_valid() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let ch0 = channel_uuid(&app, 0);
        let ch1 = channel_uuid(&app, 1);
        let deck = app
            .add_solid_color_deck(&ch0, [1.0, 0.0, 0.0, 1.0])
            .unwrap();
        let snap = app.mixer_snapshot();
        assert_eq!(snap.channels[0].decks.len(), 1);
        assert_eq!(snap.channels[1].decks.len(), 0);

        let result = app.move_deck(&deck, &ch1, None);
        assert!(result.is_ok());
        let snap = app.mixer_snapshot();
        assert_eq!(snap.channels[0].decks.len(), 0);
        assert_eq!(snap.channels[1].decks.len(), 1);
    }

    /// Deck UUIDs of a channel, in stack order.
    fn order(app: &VardaApp, ch: usize) -> Vec<String> {
        app.mixer_snapshot().channels[ch]
            .decks
            .iter()
            .map(|d| d.uuid.clone())
            .collect()
    }

    #[test]
    fn a_deck_moves_between_two_decks_of_another_channel() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let (ch0, ch1) = (channel_uuid(&app, 0), channel_uuid(&app, 1));
        let moving = app.add_solid_color_deck(&ch0, [1.0; 4]).unwrap();
        let a = app.add_solid_color_deck(&ch1, [1.0; 4]).unwrap();
        let b = app.add_solid_color_deck(&ch1, [1.0; 4]).unwrap();
        app.move_deck(&moving, &ch1, Some(&b)).unwrap();
        assert_eq!(order(&app, 1), [a, moving, b]);
        assert!(order(&app, 0).is_empty());
    }

    #[test]
    fn a_deck_moves_up_and_down_within_its_channel() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let ch0 = channel_uuid(&app, 0);
        let a = app.add_solid_color_deck(&ch0, [1.0; 4]).unwrap();
        let b = app.add_solid_color_deck(&ch0, [1.0; 4]).unwrap();
        let c = app.add_solid_color_deck(&ch0, [1.0; 4]).unwrap();
        // Down: before c, which shifts up once a leaves.
        app.move_deck(&a, &ch0, Some(&c)).unwrap();
        assert_eq!(order(&app, 0), [b.clone(), a.clone(), c.clone()]);
        // Up: to the top.
        app.move_deck(&c, &ch0, Some(&b)).unwrap();
        assert_eq!(order(&app, 0), [c.clone(), b.clone(), a.clone()]);
        // To the end.
        app.move_deck(&c, &ch0, None).unwrap();
        assert_eq!(order(&app, 0), [b, a, c]);
    }

    #[test]
    fn moving_before_a_deck_that_is_not_there_changes_nothing() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let (ch0, ch1) = (channel_uuid(&app, 0), channel_uuid(&app, 1));
        let moving = app.add_solid_color_deck(&ch0, [1.0; 4]).unwrap();
        let elsewhere = app.add_solid_color_deck(&ch0, [1.0; 4]).unwrap();
        assert!(
            app.move_deck(&moving, &ch1, Some(&elsewhere)).is_err(),
            "the anchor must be in the destination channel"
        );
        assert_eq!(order(&app, 0), [moving, elsewhere]);
    }

    #[test]
    fn reorder_deck_within_channel() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let ch0 = channel_uuid(&app, 0);
        app.add_solid_color_deck(&ch0, [1.0, 0.0, 0.0, 1.0])
            .unwrap();
        app.add_solid_color_deck(&ch0, [0.0, 1.0, 0.0, 1.0])
            .unwrap();
        app.add_solid_color_deck(&ch0, [0.0, 0.0, 1.0, 1.0])
            .unwrap();
        assert_eq!(app.mixer_snapshot().channels[0].decks.len(), 3);
        app.reorder_deck(&ch0, 0, 2).unwrap();
        assert_eq!(app.mixer_snapshot().channels[0].decks.len(), 3);
    }

    #[test]
    fn reorder_deck_same_position_noop() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let ch0 = channel_uuid(&app, 0);
        app.add_solid_color_deck(&ch0, [1.0, 0.0, 0.0, 1.0])
            .unwrap();
        app.reorder_deck(&ch0, 0, 0).unwrap();
        assert_eq!(app.mixer_snapshot().channels[0].decks.len(), 1);
    }

    #[test]
    fn reorder_deck_unknown_channel_errors() {
        let Some(mut app) = headless_app() else {
            return;
        };
        assert!(app.reorder_deck("nosuchch", 0, 1).is_err());
    }

    #[test]
    fn set_deck_opacity_unknown_deck_errors() {
        let Some(mut app) = headless_app() else {
            return;
        };
        assert!(app.set_deck_opacity("nosuchdk", 0.5).is_err());
    }

    #[test]
    fn set_deck_opacity_rejects_channel_uuid() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let ch0 = channel_uuid(&app, 0);
        assert!(
            app.set_deck_opacity(&ch0, 0.5).is_err(),
            "a channel UUID does not name a deck"
        );
    }

    #[test]
    fn set_deck_blend_mode_unknown_deck_errors() {
        let Some(mut app) = headless_app() else {
            return;
        };
        assert!(app.set_deck_blend_mode("nosuchdk", BlendMode::Add).is_err());
    }

    #[test]
    fn set_deck_solo_unknown_deck_errors() {
        let Some(mut app) = headless_app() else {
            return;
        };
        assert!(app.set_deck_solo("nosuchdk", true).is_err());
    }

    #[test]
    fn set_deck_mute_unknown_deck_errors() {
        let Some(mut app) = headless_app() else {
            return;
        };
        assert!(app.set_deck_mute("nosuchdk", true).is_err());
    }

    #[test]
    fn set_channel_opacity_clamps() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let ch0 = channel_uuid(&app, 0);
        app.set_channel_opacity(&ch0, 2.0).unwrap();
        let snap = app.mixer_snapshot();
        assert!(
            (snap.channels[0].opacity - 1.0).abs() < 1e-5,
            "should clamp to 1.0"
        );

        app.set_channel_opacity(&ch0, -1.0).unwrap();
        let snap = app.mixer_snapshot();
        assert!(
            (snap.channels[0].opacity).abs() < 1e-5,
            "should clamp to 0.0"
        );
    }

    #[test]
    fn add_channel_increases_count() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let before = app.mixer_snapshot().channels.len();
        assert_eq!(before, 2);
        app.add_channel().unwrap();
        let after = app.mixer_snapshot().channels.len();
        assert_eq!(after, 3);
    }

    #[test]
    fn remove_channel_enforces_minimum() {
        let Some(mut app) = headless_app() else {
            return;
        };
        assert_eq!(app.mixer_snapshot().channels.len(), 2);
        // Trying to remove should fail (minimum 2)
        let ch0 = channel_uuid(&app, 0);
        let result = app.remove_channel(&ch0);
        assert!(result.is_err());
        assert_eq!(app.mixer_snapshot().channels.len(), 2);
    }

    #[test]
    fn toggle_effect_unknown_uuid_errors() {
        let Some(mut app) = headless_app() else {
            return;
        };
        assert!(app.toggle_effect("nosuchfx").is_err());
    }

    #[test]
    fn set_param_invalid_path() {
        let Some(mut app) = headless_app() else {
            return;
        };
        // Non-existent param path → silent failure
        app.set_param("ch99/deck99/nonexistent_param", ParamValue::Float(0.5));
    }
}
