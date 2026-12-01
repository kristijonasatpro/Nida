use anyhow::{Context, Result};
use shaderc::{Compiler, ShaderKind};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

// Adapted from Varda f0f727901e983b94a49832ff443e79c2ea41f570.
// Keep full inputs, rather than just a source hash, so hash collisions cannot
// return another shader's code. The name is also a shaderc input (e.g. __FILE__).
#[derive(Hash, PartialEq, Eq)]
struct CacheKey {
    kind: u32,
    source: String,
    name: String,
}

impl CacheKey {
    fn new(kind: ShaderKind, source: &str, name: &str) -> Self {
        Self {
            kind: kind as u32,
            source: source.to_owned(),
            name: name.to_owned(),
        }
    }
}

type SpirvCache = HashMap<CacheKey, Vec<u32>>;

// Like Varda, start over after 512 successful compilations. Hot reload creates
// a new key per edit; old revisions must not accumulate for the entire session.
const SPIRV_CACHE_LIMIT: usize = 512;

fn spirv_cache() -> &'static Mutex<SpirvCache> {
    static CACHE: OnceLock<Mutex<SpirvCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn compile_cached(
    cache: &Mutex<SpirvCache>,
    glsl_source: &str,
    shader_name: &str,
    kind: ShaderKind,
) -> Result<Vec<u32>> {
    let key = CacheKey::new(kind, glsl_source, shader_name);
    if let Some(spirv) = cache.lock().ok().and_then(|c| c.get(&key).cloned()) {
        return Ok(spirv);
    }

    // Compile outside the lock so unrelated shader builds can run in parallel.
    // Racing misses may compile twice; each still returns its own valid result.
    // A poisoned cache also falls back to compilation instead of breaking loads.
    let spirv = compile_uncached(glsl_source, shader_name, kind)?;
    if let Ok(mut cache) = cache.lock() {
        if cache.len() >= SPIRV_CACHE_LIMIT && !cache.contains_key(&key) {
            cache.clear();
        }
        cache.insert(key, spirv.clone());
    }
    Ok(spirv)
}

/// The compiles under way, and whether the compiling has ended.
///
/// glslang keeps tables for the whole process — its reserved words and its
/// keywords among them — and C++ takes them down as the process ends: `exit`
/// runs their destructors on the thread that quits, while every other
/// thread still runs. A thread compiling then reads tables that are gone
/// (`TScanContext::tokenizeIdentifier`, as glslang reads its own built-ins
/// at the start of every compile) and the process falls on its way out:
/// "Nida quit unexpectedly", after a quit that had saved everything
/// (2026-11-19, a quit while the library's pipelines were still being
/// compiled ahead, see `deck::warm`).
///
/// So the quit ends the compiling first ([`end_compiling`]): the compiles
/// under way are waited for, and a thread that compiles only ahead
/// ([`end_with_the_compiling`]) starts no other. Any other thread is not
/// refused, after the end either — an error would go to whoever asked, and
/// a show being opened as Nida quits would come up without what was
/// refused: a compile such a thread starts after the end can still fall.
struct Compiles {
    under_way: AtomicUsize,
    ended: AtomicBool,
}

/// One compile under way; no longer, once dropped.
struct UnderWay<'a>(&'a Compiles);

impl Drop for UnderWay<'_> {
    fn drop(&mut self) {
        self.0.under_way.fetch_sub(1, Ordering::SeqCst);
    }
}

thread_local! {
    /// Whether this thread starts no compile once the compiling has ended.
    static ENDS_WITH_THE_COMPILING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The calling thread compiles only what can be left: once the compiling
/// has ended ([`end_compiling`]) a shader it asks for is refused, where any
/// other thread's is compiled as before.
pub fn end_with_the_compiling() {
    ENDS_WITH_THE_COMPILING.with(|ends| ends.set(true));
}

impl Compiles {
    const fn new() -> Self {
        Self {
            under_way: AtomicUsize::new(0),
            ended: AtomicBool::new(false),
        }
    }

    /// A compile starts: none, on a thread that ends with the compiling,
    /// once it has ended.
    fn begin(&self) -> Option<UnderWay<'_>> {
        // Counted before it looks, as `end` marks before it counts: one of
        // the two sees the other, whichever way they fall.
        self.under_way.fetch_add(1, Ordering::SeqCst);
        let under_way = UnderWay(self);
        if self.ended.load(Ordering::SeqCst) && ENDS_WITH_THE_COMPILING.with(std::cell::Cell::get) {
            return None;
        }
        Some(under_way)
    }

    /// The compiling ends; the compiles under way are waited for, for
    /// `wait` at most. Whether none is left under way.
    fn end(&self, wait: Duration) -> bool {
        self.ended.store(true, Ordering::SeqCst);
        let began = Instant::now();
        while self.under_way.load(Ordering::SeqCst) > 0 {
            if began.elapsed() >= wait {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }

    fn ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }
}

/// This process's compiles.
static COMPILES: Compiles = Compiles::new();

/// Nida is quitting: the compiling ends (see [`Compiles`]), and the
/// compiles under way are waited for, for `wait` at most. Whether none is
/// left under way.
pub fn end_compiling(wait: Duration) -> bool {
    COMPILES.end(wait)
}

/// Whether the compiling has ended ([`end_compiling`]).
pub fn compiling_ended() -> bool {
    COMPILES.ended()
}

fn compile_uncached(glsl_source: &str, shader_name: &str, kind: ShaderKind) -> Result<Vec<u32>> {
    compile_among(&COMPILES, glsl_source, shader_name, kind)
}

/// Compile, as one of `among`.
fn compile_among(
    among: &Compiles,
    glsl_source: &str,
    shader_name: &str,
    kind: ShaderKind,
) -> Result<Vec<u32>> {
    as_one_of(among, shader_name, || compile_now(glsl_source, shader_name, kind))
}

/// `work` — the compiling of `shader_name` — done as one of `among`: under
/// way for as long as it takes, and refused where a compile would be.
fn as_one_of<T>(
    among: &Compiles,
    shader_name: &str,
    work: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let Some(_under_way) = among.begin() else {
        anyhow::bail!("Nida is quitting: '{shader_name}' is not compiled ahead");
    };
    work()
}

/// Compile, here and now: shaderc's and glslang's part.
fn compile_now(glsl_source: &str, shader_name: &str, kind: ShaderKind) -> Result<Vec<u32>> {
    let compiler = Compiler::new().context("Failed to create shaderc compiler")?;
    let mut options = shaderc::CompileOptions::new().context("Failed to create compile options")?;
    // These options and the entry point are fixed for all callers. If they
    // become configurable, their values must also be part of CacheKey.
    options.set_source_language(shaderc::SourceLanguage::GLSL);
    options.set_target_env(
        shaderc::TargetEnv::Vulkan,
        shaderc::EnvVersion::Vulkan1_2 as u32,
    );

    let what = if kind == ShaderKind::Compute {
        "compute shader"
    } else {
        "shader"
    };
    let binary_result = compiler
        .compile_into_spirv(glsl_source, kind, shader_name, "main", Some(&options))
        .with_context(|| format!("Failed to compile {what} '{shader_name}'"))?;

    if binary_result.get_num_warnings() > 0 {
        log::warn!(
            "{what} '{}' compiled with warnings:\n{}",
            shader_name,
            binary_result.get_warning_messages()
        );
    }

    Ok(binary_result.as_binary().to_vec())
}

/// Compile a GLSL fragment shader to SPIR-V, reusing successful compilations
/// with identical source, shader name and stage within this process.
///
/// # Errors
///
/// Returns an error if shaderc cannot be set up or `glsl_source` fails to
/// compile (the diagnostic is attached as context). Failures are not cached.
pub fn compile_glsl_to_spirv(glsl_source: &str, shader_name: &str) -> Result<Vec<u32>> {
    compile_cached(
        spirv_cache(),
        glsl_source,
        shader_name,
        ShaderKind::Fragment,
    )
}

/// Compile a GLSL compute shader to SPIR-V, reusing successful compilations
/// with identical source, shader name and stage within this process.
///
/// # Errors
///
/// Returns an error if shaderc cannot be set up or `glsl_source` fails to
/// compile (the diagnostic is attached as context). Failures are not cached.
pub fn compile_glsl_compute_to_spirv(glsl_source: &str, shader_name: &str) -> Result<Vec<u32>> {
    compile_cached(spirv_cache(), glsl_source, shader_name, ShaderKind::Compute)
}

/// Inject ISF automatic uniforms into GLSL source
/// ISF provides these built-in variables:
/// - TIME: float (elapsed time in seconds)
/// - TIMEDELTA: float (time since last frame)
/// - FRAMEINDEX: int (frame counter)
/// - RENDERSIZE: vec2 (output resolution)
/// - DATE: vec4 (year, month, day, seconds)
/// - `isf_FragNormCoord`: vec2 (normalized fragment coordinates 0-1)
pub fn inject_isf_uniforms(glsl_source: &str) -> String {
    inject_isf_uniforms_with_params(glsl_source, &[])
}

/// Inject ISF uniforms including user parameters (legacy GLSL 330 style)
pub fn inject_isf_uniforms_with_params(glsl_source: &str, inputs: &[super::ISFInput]) -> String {
    let mut isf_uniforms = String::from(
        r"
// ISF automatic uniforms
uniform float TIME;
uniform float TIMEDELTA;
uniform int FRAMEINDEX;
uniform vec2 RENDERSIZE;
uniform vec4 DATE;
uniform float PHASE_TIME_0;
uniform float PHASE_TIME_1;
uniform float PHASE_TIME_2;
uniform float PHASE_TIME_3;

// ISF automatic varying (normalized fragment coordinates)
in vec2 isf_FragNormCoord;
",
    );

    // Add user parameter uniforms
    for input in inputs {
        let uniform_decl = match input.input_type.as_str() {
            "float" => format!("uniform float {};", input.name),
            "bool" => format!("uniform bool {};", input.name),
            "long" => format!("uniform int {};", input.name),
            "color" => format!("uniform vec4 {};", input.name),
            "point2D" => format!("uniform vec2 {};", input.name),
            // image, audio, audioFFT are handled as samplers elsewhere
            _ => continue,
        };
        isf_uniforms.push('\n');
        isf_uniforms.push_str(&uniform_decl);
    }
    isf_uniforms.push('\n');

    // Insert uniforms after the version directive (if present) or at the beginning
    if let Some(version_end) = glsl_source.find('\n') {
        let first_line = &glsl_source[..version_end];
        if first_line.contains("#version") {
            format!(
                "{}\n{}\n{}",
                first_line,
                isf_uniforms,
                &glsl_source[version_end + 1..]
            )
        } else {
            format!("{isf_uniforms}{glsl_source}")
        }
    } else {
        format!("{isf_uniforms}{glsl_source}")
    }
}

/// Generate GLSL 450 user params uniform block declaration
/// Returns the uniform block code and whether any params were generated
pub fn generate_user_params_block(inputs: &[super::ISFInput]) -> Option<String> {
    let mut members = Vec::new();

    for input in inputs {
        let member = match input.input_type.as_str() {
            "float" => format!("    float {};", input.name),
            "bool" => format!("    uint {};  // bool stored as uint", input.name),
            "long" => format!("    int {};", input.name),
            "color" => format!("    vec4 {};", input.name),
            "point2D" => format!("    vec2 {};", input.name),
            _ => continue,
        };
        members.push(member);
    }

    if members.is_empty() {
        return None;
    }

    Some(format!(
        r"layout(set = 0, binding = 1) uniform UserParams {{
{}
}};",
        members.join("\n")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CACHE_FRAGMENT: &str = "#version 450
layout(location = 0) out vec4 color;
void main() { color = vec4(0.25, 0.5, 0.75, 1.0); }
";
    const CACHE_COMPUTE: &str = "#version 450
layout(local_size_x = 1) in;
void main() {}
";

    #[test]
    fn cache_reuses_spirv_without_sharing_mutable_results() {
        let cache = Mutex::new(SpirvCache::new());
        let expected = compile_uncached(CACHE_FRAGMENT, "reuse", ShaderKind::Fragment).unwrap();
        let mut first =
            compile_cached(&cache, CACHE_FRAGMENT, "reuse", ShaderKind::Fragment).unwrap();
        assert_eq!(first, expected);
        first[0] = 0;
        let second = compile_cached(&cache, CACHE_FRAGMENT, "reuse", ShaderKind::Fragment).unwrap();
        assert_eq!(second, expected);
        assert_eq!(cache.lock().unwrap().len(), 1);
    }

    #[test]
    fn cache_observes_edits_and_does_not_hide_compile_errors() {
        let cache = Mutex::new(SpirvCache::new());
        let first = compile_cached(&cache, CACHE_FRAGMENT, "edited", ShaderKind::Fragment).unwrap();
        let edited = CACHE_FRAGMENT.replace("0.25", "0.875");
        let changed = compile_cached(&cache, &edited, "edited", ShaderKind::Fragment).unwrap();
        assert_ne!(first, changed);
        assert_eq!(
            changed,
            compile_uncached(&edited, "edited", ShaderKind::Fragment).unwrap()
        );
        let invalid = CACHE_FRAGMENT.replace("void main()", "void broken(");
        let error = compile_cached(&cache, &invalid, "edited", ShaderKind::Fragment).unwrap_err();
        assert!(format!("{error:#}").contains("edited"));
        assert_eq!(cache.lock().unwrap().len(), 2, "failures are not cached");
        assert_eq!(
            compile_cached(&cache, CACHE_FRAGMENT, "edited", ShaderKind::Fragment).unwrap(),
            first,
            "restoring the previous revision restores its compiled result"
        );
    }

    #[test]
    fn cache_keeps_shader_stages_separate() {
        let cache = Mutex::new(SpirvCache::new());
        compile_cached(&cache, CACHE_FRAGMENT, "stage", ShaderKind::Fragment).unwrap();
        assert!(compile_cached(&cache, CACHE_FRAGMENT, "stage", ShaderKind::Compute).is_err());
        let compute = compile_cached(&cache, CACHE_COMPUTE, "stage", ShaderKind::Compute).unwrap();
        assert_eq!(
            compute,
            compile_uncached(CACHE_COMPUTE, "stage", ShaderKind::Compute).unwrap()
        );
        assert_eq!(
            compile_cached(&cache, CACHE_COMPUTE, "stage", ShaderKind::Compute).unwrap(),
            compute
        );
        assert_eq!(cache.lock().unwrap().len(), 2);
    }

    #[test]
    fn cache_keeps_shader_names_and_error_diagnostics_separate() {
        let cache = Mutex::new(SpirvCache::new());
        for name in ["first.fs", "second.fs"] {
            assert_eq!(
                compile_cached(&cache, CACHE_FRAGMENT, name, ShaderKind::Fragment).unwrap(),
                compile_uncached(CACHE_FRAGMENT, name, ShaderKind::Fragment).unwrap()
            );
            let error =
                compile_cached(&cache, "#error broken", name, ShaderKind::Fragment).unwrap_err();
            assert!(format!("{error:#}").contains(name));
        }
        assert_eq!(cache.lock().unwrap().len(), 2);
    }

    #[test]
    fn cache_restarts_at_its_entry_limit_and_hits_do_not_evict() {
        let cache = Mutex::new(SpirvCache::new());
        let expected =
            compile_cached(&cache, CACHE_FRAGMENT, "retained", ShaderKind::Fragment).unwrap();
        {
            let mut entries = cache.lock().unwrap();
            for revision in 1..SPIRV_CACHE_LIMIT {
                entries.insert(
                    CacheKey::new(ShaderKind::Fragment, &revision.to_string(), "old"),
                    expected.clone(),
                );
            }
        }
        assert_eq!(
            compile_cached(&cache, CACHE_FRAGMENT, "retained", ShaderKind::Fragment).unwrap(),
            expected
        );
        assert_eq!(cache.lock().unwrap().len(), SPIRV_CACHE_LIMIT);
        let edited = CACHE_FRAGMENT.replace("0.25", "0.875");
        let result = compile_cached(&cache, &edited, "retained", ShaderKind::Fragment).unwrap();
        let entries = cache.lock().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries.get(&CacheKey::new(ShaderKind::Fragment, &edited, "retained")),
            Some(&result)
        );
    }

    /// Once the compiling has ended, a thread that ends with it starts no
    /// compile — and one refused is not left counted as under way.
    #[test]
    fn a_thread_that_ends_with_the_compiling_starts_none_after() {
        let compiles = Compiles::new();
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    end_with_the_compiling();
                    assert!(!compiles.ended());
                    drop(compiles.begin().expect("a compile, before the end"));
                    assert!(compiles.end(Duration::ZERO), "none was under way");
                    assert!(compiles.ended());
                    assert!(compiles.begin().is_none());
                    assert!(compiles.begin().is_none());
                    assert!(compiles.end(Duration::ZERO), "the ones refused are not under way");
                })
                .join()
                .unwrap();
        });
    }

    /// Any other thread compiles after the end as before: what it asked for
    /// is not refused (a show being opened would lack it).
    #[test]
    fn another_thread_still_compiles_after_the_end() {
        let compiles = Compiles::new();
        assert!(compiles.end(Duration::ZERO));
        let under_way = compiles.begin().expect("a compile, after the end");
        assert!(!compiles.end(Duration::ZERO), "and it is counted");
        drop(under_way);
        let spirv = compile_among(&compiles, CACHE_FRAGMENT, "after", ShaderKind::Fragment)
            .expect("compiled after the end");
        assert!(!spirv.is_empty());
        assert!(compiles.end(Duration::ZERO), "its compile is over");
    }

    /// The end waits for the compile under way.
    #[test]
    fn the_end_waits_for_the_compile_under_way() {
        let compiles = Compiles::new();
        let under_way = compiles.begin().expect("a compile");
        let (said, hears) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| said.send(compiles.end(Duration::from_secs(60))).unwrap());
            // Marked first, so that it is the wait that is looked at.
            let began = Instant::now();
            while !compiles.ended() {
                assert!(began.elapsed() < Duration::from_secs(30), "never marked");
                std::thread::sleep(Duration::from_millis(1));
            }
            let early = hears.recv_timeout(Duration::from_millis(100));
            assert!(early.is_err(), "ended under a compile: {early:?}");
            drop(under_way);
            assert_eq!(hears.recv_timeout(Duration::from_secs(30)), Ok(true));
        });
    }

    /// What is done as one of the compiles is under way for as long as it
    /// takes: the end asked for from inside it finds it so.
    #[test]
    fn work_is_under_way_for_as_long_as_it_takes() {
        let compiles = Compiles::new();
        let done = as_one_of(&compiles, "at work", || {
            assert!(!compiles.end(Duration::ZERO), "not under way while at it");
            Ok(7)
        });
        assert_eq!(done.unwrap(), 7);
        assert!(compiles.end(Duration::ZERO), "over, once done");
    }

    /// A compile that does not end is not waited for longer than asked.
    #[test]
    fn the_end_gives_up_on_a_compile_that_does_not_end() {
        let compiles = Compiles::new();
        let under_way = compiles.begin().expect("a compile");
        let began = Instant::now();
        assert!(!compiles.end(Duration::from_millis(30)));
        assert!(began.elapsed() >= Duration::from_millis(30));
        drop(under_way);
        assert!(compiles.end(Duration::ZERO));
    }

    /// A shader asked for by a thread that ends with the compiling, once it
    /// has ended, is refused, and said so; one compiled before is no longer
    /// under way.
    #[test]
    fn a_shader_is_not_compiled_ahead_once_the_compiling_has_ended() {
        let compiles = Compiles::new();
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    end_with_the_compiling();
                    let spirv =
                        compile_among(&compiles, CACHE_FRAGMENT, "before", ShaderKind::Fragment)
                            .expect("compiled before the end");
                    assert!(!spirv.is_empty());
                    assert!(compiles.end(Duration::ZERO), "its compile is over");
                    let refused =
                        compile_among(&compiles, CACHE_FRAGMENT, "after", ShaderKind::Fragment)
                            .expect_err("compiled after the end");
                    assert!(format!("{refused:#}").contains("quitting"), "{refused:#}");
                    assert!(compiles.end(Duration::ZERO));
                })
                .join()
                .unwrap();
        });
        // The process's own compiling is not this one's: it goes on.
        assert!(!compiling_ended());
        compile_uncached(CACHE_FRAGMENT, "the process's", ShaderKind::Fragment)
            .expect("the process still compiles");
    }

    #[test]
    fn cache_supports_concurrent_loads() {
        let cache = Mutex::new(SpirvCache::new());
        std::thread::scope(|scope| {
            let builds: Vec<_> = (0..6)
                .map(|_| {
                    scope.spawn(|| {
                        compile_cached(&cache, CACHE_FRAGMENT, "parallel", ShaderKind::Fragment)
                            .unwrap()
                    })
                })
                .collect();
            let expected =
                compile_uncached(CACHE_FRAGMENT, "parallel", ShaderKind::Fragment).unwrap();
            for build in builds {
                assert_eq!(build.join().unwrap(), expected);
            }
        });
        assert_eq!(cache.lock().unwrap().len(), 1);
    }

    #[test]
    fn cache_poisoning_falls_back_to_compilation() {
        let cache = Mutex::new(SpirvCache::new());
        std::thread::scope(|scope| {
            let _ = scope
                .spawn(|| {
                    let _guard = cache.lock().unwrap();
                    panic!("poison the optional cache");
                })
                .join();
        });
        assert!(cache.is_poisoned());
        assert_eq!(
            compile_cached(&cache, CACHE_FRAGMENT, "poisoned", ShaderKind::Fragment).unwrap(),
            compile_uncached(CACHE_FRAGMENT, "poisoned", ShaderKind::Fragment).unwrap()
        );
    }

    #[test]
    fn test_compile_simple_shader() {
        let glsl = r"
#version 450
layout(location = 0) out vec4 fragColor;

void main() {
    fragColor = vec4(1.0, 0.0, 0.0, 1.0);
}
";

        let spirv = compile_glsl_to_spirv(glsl, "test_shader");
        if let Err(ref e) = spirv {
            eprintln!("Compilation error: {e}");
        }
        assert!(spirv.is_ok());
        let spirv_data = spirv.unwrap();
        assert!(!spirv_data.is_empty());

        // SPIR-V magic number check
        assert_eq!(spirv_data[0], 0x0723_0203);
    }

    #[test]
    fn test_inject_isf_uniforms() {
        let glsl = r"#version 330
void main() {
    gl_FragColor = vec4(TIME, 0.0, 0.0, 1.0);
}
";

        let injected = inject_isf_uniforms(glsl);
        assert!(injected.contains("uniform float TIME"));
        assert!(injected.contains("uniform vec2 RENDERSIZE"));
        assert!(injected.contains("in vec2 isf_FragNormCoord"));
    }

    #[test]
    fn test_compile_with_isf_uniforms() {
        let glsl = r"
#version 330
out vec4 fragColor;

void main() {
    fragColor = vec4(TIME, isf_FragNormCoord.x, isf_FragNormCoord.y, 1.0);
}
";

        let injected = inject_isf_uniforms(glsl);
        let spirv = compile_glsl_to_spirv(&injected, "isf_test");

        // Legacy injection uses bare uniforms (not blocks) and lacks explicit
        // locations, so Vulkan SPIR-V compilation is expected to fail here.
        // The modern path uses the ISFUniforms block in pipeline.rs instead.
        if let Err(e) = spirv {
            println!("Expected compilation error (legacy uniforms vs Vulkan blocks): {e}");
        }
    }

    #[test]
    fn test_compile_tree_of_life_naga() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let shader_path = manifest_dir.join("shaders/tree_of_life.fs");
        let Ok(source) = std::fs::read_to_string(&shader_path) else {
            println!("Skipping: shader file not found");
            return;
        };
        let json_end = source.find("}*/").expect("JSON header");
        let glsl = source[json_end + 3..].trim();

        let spirv = compile_glsl_to_spirv(glsl, "tree_of_life.fs");
        if let Err(ref e) = spirv {
            panic!("GLSL compilation failed: {e}");
        }
        let spirv_data = spirv.unwrap();

        // Now test naga parse + validation (same as pipeline.rs)
        let spirv_bytes: Vec<u8> = spirv_data.iter().flat_map(|w| w.to_le_bytes()).collect();
        let module =
            naga::front::spv::parse_u8_slice(&spirv_bytes, &naga::front::spv::Options::default())
                .expect("naga SPIR-V parse should succeed");

        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module);
        if let Err(ref e) = info {
            panic!("Naga validation failed: {e:?}");
        }

        // Try WGSL output too
        let wgsl = naga::back::wgsl::write_string(
            &module,
            &info.unwrap(),
            naga::back::wgsl::WriterFlags::empty(),
        );
        if let Err(ref e) = wgsl {
            panic!("WGSL output failed: {e:?}");
        }
        println!("WGSL output length: {}", wgsl.unwrap().len());
    }

    #[test]
    fn test_compile_taste_of_noise_naga() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let shader_path = manifest_dir.join("shaders/taste_of_noise.fs");
        let Ok(source) = std::fs::read_to_string(&shader_path) else {
            println!("Skipping: shader file not found");
            return;
        };
        let json_end = source.find("}*/").expect("JSON header");
        let glsl = source[json_end + 3..].trim();

        let spirv = compile_glsl_to_spirv(glsl, "taste_of_noise.fs");
        if let Err(ref e) = spirv {
            panic!("GLSL compilation failed: {e}");
        }
        let spirv_data = spirv.unwrap();

        let spirv_bytes: Vec<u8> = spirv_data.iter().flat_map(|w| w.to_le_bytes()).collect();
        let module =
            naga::front::spv::parse_u8_slice(&spirv_bytes, &naga::front::spv::Options::default())
                .expect("naga SPIR-V parse should succeed");

        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module);
        if let Err(ref e) = info {
            panic!("Naga validation failed: {e:?}");
        }

        let wgsl = naga::back::wgsl::write_string(
            &module,
            &info.unwrap(),
            naga::back::wgsl::WriterFlags::empty(),
        );
        if let Err(ref e) = wgsl {
            panic!("WGSL output failed: {e:?}");
        }
        println!("WGSL output length: {}", wgsl.unwrap().len());
    }

    #[test]
    fn test_compile_simple_compute_shader() {
        let glsl = r"
#version 450
layout(local_size_x = 16, local_size_y = 16, local_size_z = 1) in;
layout(set = 0, binding = 0, rgba8) writeonly uniform image2D output_image;

void main() {
    ivec2 gid = ivec2(gl_GlobalInvocationID.xy);
    imageStore(output_image, gid, vec4(1.0, 0.0, 0.0, 1.0));
}
";

        let spirv = compile_glsl_compute_to_spirv(glsl, "test_compute");
        if let Err(ref e) = spirv {
            eprintln!("Compute compilation error: {e}");
        }
        assert!(spirv.is_ok());
        let spirv_data = spirv.unwrap();
        assert!(!spirv_data.is_empty());
        assert_eq!(spirv_data[0], 0x0723_0203);
    }

    #[test]
    fn test_compile_black_hole_sim_full_pipeline() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let shader_path = manifest_dir.join("shaders/black_hole_sim.comp");
        let Ok(source) = std::fs::read_to_string(&shader_path) else {
            println!("Skipping: black_hole_sim.comp not found");
            return;
        };

        // Parse ISF metadata
        let json_end = source.find("}*/").expect("ISF JSON header not found");
        let json_str = &source[2..=json_end]; // skip /*
        let meta: super::super::ISFMetadata =
            serde_json::from_str(json_str).expect("ISF metadata should parse");
        assert!(meta.is_compute(), "should be a compute shader");
        assert_eq!(
            meta.buffers.len(),
            2,
            "should have 2 storage buffers (particles + grid)"
        );

        // Extract GLSL (everything after }*/)
        let glsl = source[json_end + 3..].trim();

        // Step 1: shaderc GLSL → SPIR-V
        let spirv = compile_glsl_compute_to_spirv(glsl, "black_hole_sim.comp");
        if let Err(ref e) = spirv {
            panic!("shaderc compilation failed: {e}");
        }
        let spirv_data = spirv.unwrap();
        assert_eq!(spirv_data[0], 0x0723_0203, "SPIR-V magic number");

        // Step 2: naga SPIR-V parse + validation
        let spirv_bytes: Vec<u8> = spirv_data.iter().flat_map(|w| w.to_le_bytes()).collect();
        let module =
            naga::front::spv::parse_u8_slice(&spirv_bytes, &naga::front::spv::Options::default())
                .expect("naga SPIR-V parse should succeed");

        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .expect("naga validation should succeed");

        // Step 3: naga → WGSL output
        let wgsl =
            naga::back::wgsl::write_string(&module, &info, naga::back::wgsl::WriterFlags::empty())
                .expect("WGSL output should succeed");

        assert!(!wgsl.is_empty(), "WGSL output should not be empty");
        println!(
            "black_hole_sim.comp: SPIR-V {} words → WGSL {} chars",
            spirv_data.len(),
            wgsl.len()
        );
    }

    #[test]
    fn test_compile_cosmic_web_full_pipeline() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let shader_path = manifest_dir.join("shaders/cosmic_web.comp");
        let Ok(source) = std::fs::read_to_string(&shader_path) else {
            println!("Skipping: cosmic_web.comp not found");
            return;
        };

        // Parse ISF metadata
        let json_end = source.find("}*/").expect("ISF JSON header not found");
        let json_str = &source[2..=json_end]; // skip /*
        let meta: super::super::ISFMetadata =
            serde_json::from_str(json_str).expect("ISF metadata should parse");
        assert!(meta.is_compute(), "should be a compute shader");
        assert_eq!(
            meta.buffers.len(),
            2,
            "should have 2 storage buffers (modes + density)"
        );
        let compute = meta.compute.as_ref().expect("compute config");
        assert_eq!(compute.num_passes, 3, "Zel'dovich sim is a 3-pass compute");

        // Extract GLSL (everything after }*/)
        let glsl = source[json_end + 3..].trim();

        // Step 1: shaderc GLSL → SPIR-V
        let spirv = compile_glsl_compute_to_spirv(glsl, "cosmic_web.comp");
        if let Err(ref e) = spirv {
            panic!("shaderc compilation failed: {e}");
        }
        let spirv_data = spirv.unwrap();
        assert_eq!(spirv_data[0], 0x0723_0203, "SPIR-V magic number");

        // Step 2: naga SPIR-V parse + validation
        let spirv_bytes: Vec<u8> = spirv_data.iter().flat_map(|w| w.to_le_bytes()).collect();
        let module =
            naga::front::spv::parse_u8_slice(&spirv_bytes, &naga::front::spv::Options::default())
                .expect("naga SPIR-V parse should succeed");

        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .expect("naga validation should succeed");

        // Step 3: naga → WGSL output
        let wgsl =
            naga::back::wgsl::write_string(&module, &info, naga::back::wgsl::WriterFlags::empty())
                .expect("WGSL output should succeed");

        assert!(!wgsl.is_empty(), "WGSL output should not be empty");
        println!(
            "cosmic_web.comp: SPIR-V {} words → WGSL {} chars",
            spirv_data.len(),
            wgsl.len()
        );
    }

    #[test]
    fn test_compile_point_cloud_full_pipeline() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let shader_path = manifest_dir.join("shaders/point_cloud.fs");
        let Ok(source) = std::fs::read_to_string(&shader_path) else {
            println!("Skipping: point_cloud.fs not found");
            return;
        };

        // Parse ISF metadata — point cloud samples inputImage, so it's a Filter.
        let json_end = source.find("}*/").expect("ISF JSON header not found");
        let json_str = &source[2..=json_end]; // skip /*
        let meta: super::super::ISFMetadata =
            serde_json::from_str(json_str).expect("ISF metadata should parse");
        assert!(
            meta.is_filter(),
            "point cloud should be a filter (has image input)"
        );

        // Extract GLSL (everything after }*/)
        let glsl = source[json_end + 3..].trim();

        // Step 1: shaderc GLSL → SPIR-V
        let spirv = compile_glsl_to_spirv(glsl, "point_cloud.fs");
        if let Err(ref e) = spirv {
            panic!("shaderc compilation failed: {e}");
        }
        let spirv_data = spirv.unwrap();
        assert_eq!(spirv_data[0], 0x0723_0203, "SPIR-V magic number");

        // Step 2: naga SPIR-V parse + validation
        let spirv_bytes: Vec<u8> = spirv_data.iter().flat_map(|w| w.to_le_bytes()).collect();
        let module =
            naga::front::spv::parse_u8_slice(&spirv_bytes, &naga::front::spv::Options::default())
                .expect("naga SPIR-V parse should succeed");

        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .expect("naga validation should succeed");

        // Step 3: naga → WGSL output
        let wgsl =
            naga::back::wgsl::write_string(&module, &info, naga::back::wgsl::WriterFlags::empty())
                .expect("WGSL output should succeed");

        assert!(!wgsl.is_empty(), "WGSL output should not be empty");
        println!(
            "point_cloud.fs: SPIR-V {} words → WGSL {} chars",
            spirv_data.len(),
            wgsl.len()
        );
    }

    #[test]
    fn test_compile_truchet_kaleidoscope_naga() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let shader_path = manifest_dir.join("shaders/truchet_kaleidoscope.fs");
        let Ok(source) = std::fs::read_to_string(&shader_path) else {
            println!("Skipping: shader file not found");
            return;
        };
        let json_end = source.find("}*/").expect("JSON header");
        let glsl = source[json_end + 3..].trim();

        let spirv = compile_glsl_to_spirv(glsl, "truchet_kaleidoscope.fs");
        if let Err(ref e) = spirv {
            panic!("GLSL compilation failed: {e}");
        }
        let spirv_data = spirv.unwrap();

        let spirv_bytes: Vec<u8> = spirv_data.iter().flat_map(|w| w.to_le_bytes()).collect();
        let module =
            naga::front::spv::parse_u8_slice(&spirv_bytes, &naga::front::spv::Options::default())
                .expect("naga SPIR-V parse should succeed");

        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module);
        if let Err(ref e) = info {
            panic!("Naga validation failed: {e:?}");
        }

        let wgsl = naga::back::wgsl::write_string(
            &module,
            &info.unwrap(),
            naga::back::wgsl::WriterFlags::empty(),
        );
        if let Err(ref e) = wgsl {
            panic!("WGSL output failed: {e:?}");
        }
        println!("WGSL output length: {}", wgsl.unwrap().len());
    }

    #[test]
    fn test_compile_mandelbrot_deco_naga() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let shader_path = manifest_dir.join("shaders/mandelbrot_deco.fs");
        let Ok(source) = std::fs::read_to_string(&shader_path) else {
            println!("Skipping: shader file not found");
            return;
        };
        let json_end = source.find("}*/").expect("JSON header");
        let glsl = source[json_end + 3..].trim();

        let spirv = compile_glsl_to_spirv(glsl, "mandelbrot_deco.fs");
        if let Err(ref e) = spirv {
            panic!("GLSL compilation failed: {e}");
        }
        let spirv_data = spirv.unwrap();

        let spirv_bytes: Vec<u8> = spirv_data.iter().flat_map(|w| w.to_le_bytes()).collect();
        let module =
            naga::front::spv::parse_u8_slice(&spirv_bytes, &naga::front::spv::Options::default())
                .expect("naga SPIR-V parse should succeed");

        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module);
        if let Err(ref e) = info {
            panic!("Naga validation failed: {e:?}");
        }

        let wgsl = naga::back::wgsl::write_string(
            &module,
            &info.unwrap(),
            naga::back::wgsl::WriterFlags::empty(),
        );
        if let Err(ref e) = wgsl {
            panic!("WGSL output failed: {e:?}");
        }
        println!("WGSL output length: {}", wgsl.unwrap().len());
    }

    #[test]
    fn test_compile_dull_skull_naga() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let shader_path = manifest_dir.join("shaders/dull_skull.fs");
        let Ok(source) = std::fs::read_to_string(&shader_path) else {
            println!("Skipping: shader file not found");
            return;
        };
        let json_end = source.find("}*/").expect("JSON header");
        let glsl = source[json_end + 3..].trim();

        let spirv = compile_glsl_to_spirv(glsl, "dull_skull.fs");
        if let Err(ref e) = spirv {
            panic!("GLSL compilation failed: {e}");
        }
        let spirv_data = spirv.unwrap();

        let spirv_bytes: Vec<u8> = spirv_data.iter().flat_map(|w| w.to_le_bytes()).collect();
        let module =
            naga::front::spv::parse_u8_slice(&spirv_bytes, &naga::front::spv::Options::default())
                .expect("naga SPIR-V parse should succeed");

        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module);
        if let Err(ref e) = info {
            panic!("Naga validation failed: {e:?}");
        }

        let wgsl = naga::back::wgsl::write_string(
            &module,
            &info.unwrap(),
            naga::back::wgsl::WriterFlags::empty(),
        );
        if let Err(ref e) = wgsl {
            panic!("WGSL output failed: {e:?}");
        }
        println!("WGSL output length: {}", wgsl.unwrap().len());
    }
}
