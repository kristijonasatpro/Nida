//! Pipelines compiled ahead. A shader's pipeline is compiled the first time
//! the shader is used on a device and kept (see `renderer::pipeline`), and
//! compiling is what adding an input or an effect costs — the show waiting,
//! when it is added while the show runs. So the pipelines the show is likely
//! to ask for are compiled here, on a thread of their own, as Nida starts:
//! by the time a shader is picked its pipeline is there.
//!
//! The pipeline alone: no effect or input is made for it, nothing is
//! uploaded, no texture is taken. And a shader the GPU will not have is an
//! error taken on this thread (see `Compiled::checked`): nothing of it
//! reaches the layer the show is drawing meanwhile.

use std::time::{Duration, Instant};

use super::{Deck, Effect};
use crate::isf::ISFShader;
use crate::renderer::context::GpuContext;

/// What came of compiling ahead.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Warmed {
    /// Pipelines compiled, and there for the show now.
    pub made: usize,
    /// Shaders whose pipeline was there already.
    pub there: usize,
    /// Shaders left as they are: a compute shader, which is made another
    /// way; any, once there is no more room to compile ahead in.
    pub left: usize,
    /// The shaders that could not be compiled, or that the GPU would not
    /// have, by name: compiled when asked for, and said there.
    pub failed: Vec<String>,
}

/// Compile the pipeline of each of `filters` as an effect's and of each of
/// `generators` as an input's, here and now. `pause` is waited between
/// two, for the show's sake.
pub fn warm_now(
    context: &GpuContext,
    filters: &[ISFShader],
    generators: &[ISFShader],
    pause: Duration,
) -> Warmed {
    warm_until(context, filters, generators, pause, &|| false)
}

/// As [`warm_now`], until `stop` says so: asked before each shader, and the
/// shaders not reached by then are left — as is one that could not be
/// compiled as it was told to stop.
pub fn warm_until(
    context: &GpuContext,
    filters: &[ISFShader],
    generators: &[ISFShader],
    pause: Duration,
    stop: &dyn Fn() -> bool,
) -> Warmed {
    let mut warmed = Warmed::default();
    let ahead = filters
        .iter()
        .map(|shader| (shader, true))
        .chain(generators.iter().map(|shader| (shader, false)));
    for (shader, as_effect) in ahead {
        if stop() || shader.metadata.is_compute() || !context.pipelines.room_ahead() {
            warmed.left += 1;
            continue;
        }
        let compiled = if as_effect {
            Effect::compile_ahead(context, shader)
        } else {
            Deck::compile_ahead(context, shader)
        };
        match compiled {
            Ok(true) => warmed.made += 1,
            Ok(false) => warmed.there += 1,
            // Refused, or cut short, as it was told to stop: left, not failed.
            Err(_) if stop() => warmed.left += 1,
            Err(e) => {
                log::debug!("Not compiled ahead: {}: {e:#}", shader.name());
                warmed.failed.push(shader.name());
            }
        }
        if !pause.is_zero() {
            std::thread::sleep(pause);
        }
    }
    warmed
}

/// As [`warm_now`], on a thread of its own that gives way to everything the
/// show does; what came of it is in the log. It stops when Nida quits: the
/// quit waits for the compile it is in, for a time, and it starts no other
/// (see `isf::compiler`).
pub fn warm_in_background(
    context: GpuContext,
    filters: Vec<ISFShader>,
    generators: Vec<ISFShader>,
) {
    let spawned = std::thread::Builder::new()
        .name("pipeline-warm".into())
        .spawn(move || {
            lower_priority();
            crate::isf::compiler::end_with_the_compiling();
            let began = Instant::now();
            let quitting = crate::isf::compiler::compiling_ended;
            let warmed = warm_until(&context, &filters, &generators, PAUSE, &quitting);
            log::info!(
                "Compiled ahead: {} shaders' pipelines in {:.1} s ({} there already, {} left){}",
                warmed.made,
                began.elapsed().as_secs_f32(),
                warmed.there,
                warmed.left,
                if warmed.failed.is_empty() {
                    String::new()
                } else {
                    format!("; could not be: {}", warmed.failed.join(", "))
                }
            );
        });
    if let Err(e) = spawned {
        log::warn!("No thread to compile shaders ahead on: {e}");
    }
}

/// Between two pipelines compiled ahead in the background.
const PAUSE: Duration = Duration::from_millis(2);

/// Run the calling thread at the priority macOS gives work nobody is
/// waiting for.
fn lower_priority() {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: sets the calling thread's own class; no pointers.
        let set =
            unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0) };
        if set != 0 {
            log::debug!("pipeline-warm priority not lowered: {set}");
        }
    }
}
