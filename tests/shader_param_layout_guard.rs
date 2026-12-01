//! Guard: every shipped shader's `UserParams` block must match the byte layout the
//! engine writes into it.
//!
//! The user-parameter binding is created with `min_binding_size: None`, so wgpu never
//! checks it. The engine serialises parameters in `INPUTS` order using std140 rules and
//! the shader reads them positionally, which means a shader that declares its block in a
//! different order — or that loses a member to SPIR-V dead-code elimination — reads
//! neighbouring parameters' bytes. Nothing crashes; the shader just silently misbehaves,
//! and `shader_pipeline_guard.rs` still passes because the pipeline builds and renders
//! fine.
//!
//! This became a live risk when parameters started moving into `PHASE_INPUTS`: the engine
//! integrates those itself, so the shader body stops referencing them and they become
//! exactly the dead uniforms the compiler is entitled to strip. See
//! [/spec/phase-accumulators.md](/spec/phase-accumulators.md).

use varda::isf::{compile_glsl_compute_to_spirv, compile_glsl_to_spirv, ISFShader};
use varda::params::ShaderParams;

fn shader_paths() -> Vec<std::path::PathBuf> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("shaders");
    let mut paths: Vec<_> = std::fs::read_dir(&dir)
        .expect("shaders dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("fs" | "comp")))
        .collect();
    paths.sort();
    paths
}

/// std140 offsets the engine will write, derived the same way `ShaderParams` does.
fn expected_offsets(params: &ShaderParams) -> Vec<(String, u32)> {
    let mut offset = 0u32;
    let mut out = Vec::new();
    for name in &params.param_order {
        let Some(value) = params.values.get(name) else {
            continue;
        };
        let (align, size) = match value {
            varda::params::ParamValue::Float(_)
            | varda::params::ParamValue::Bool(_)
            | varda::params::ParamValue::Long(_) => (4, 4),
            varda::params::ParamValue::Point2D(_) => (8, 8),
            varda::params::ParamValue::Color(_) => (16, 16),
        };
        offset = offset.div_ceil(align) * align;
        out.push((name.clone(), offset));
        offset += size;
    }
    out
}

/// Reflect the user-parameter uniform block out of compiled SPIR-V.
///
/// The engine binds this block by index — it is always the last uniform binding — not
/// by name, and shaders variously call it `UserParams`, `FilterParams`, or
/// `TransitionParams`. Match the engine: take the highest-bound uniform struct that
/// isn't `ISFUniforms`.
///
/// Returns `None` when the shader declares no such block, which is the correct state
/// for a shader with no parameters.
fn reflect_user_params(spirv: &[u32]) -> Option<Vec<(String, u32)>> {
    let bytes: Vec<u8> = spirv.iter().flat_map(|w| w.to_le_bytes()).collect();
    let module =
        naga::front::spv::parse_u8_slice(&bytes, &naga::front::spv::Options::default()).ok()?;

    let mut best: Option<(u32, Vec<(String, u32)>)> = None;
    for (_, var) in module.global_variables.iter() {
        if var.space != naga::AddressSpace::Uniform {
            continue;
        }
        let ty = &module.types[var.ty];
        let naga::TypeInner::Struct { members, .. } = &ty.inner else {
            continue;
        };
        if ty.name.as_deref() == Some("ISFUniforms") {
            continue;
        }
        let binding = var.binding.as_ref().map_or(0, |b| b.binding);
        let layout = members
            .iter()
            .map(|m| (m.name.clone().unwrap_or_default(), m.offset))
            .collect();
        if best.as_ref().is_none_or(|(b, _)| binding > *b) {
            best = Some((binding, layout));
        }
    }
    best.map(|(_, layout)| layout)
}

#[test]
fn every_shader_user_params_block_matches_engine_layout() {
    let mut checked = 0;
    let mut skipped_no_params = 0;
    let mut failures = Vec::new();

    for path in shader_paths() {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let Ok(shader) = ISFShader::from_file(path.to_str().unwrap()) else {
            failures.push(format!("{name}: failed to parse"));
            continue;
        };

        let inputs = shader.metadata.inputs.as_deref().unwrap_or(&[]);
        let params = ShaderParams::from_inputs(inputs);
        if params.is_empty() {
            skipped_no_params += 1;
            continue;
        }

        let compiled = if shader.metadata.is_compute() {
            compile_glsl_compute_to_spirv(&shader.fragment_source, &name)
        } else {
            compile_glsl_to_spirv(&shader.fragment_source, &name)
        };
        let spirv = match compiled {
            Ok(spirv) => spirv,
            Err(err) => {
                failures.push(format!("{name}: failed to compile: {err:#}"));
                continue;
            }
        };

        let Some(actual) = reflect_user_params(&spirv) else {
            failures.push(format!(
                "{name}: declares {} parameter(s) but has no UserParams block",
                params.param_order.len()
            ));
            continue;
        };

        checked += 1;
        let expected = expected_offsets(&params);
        if actual.len() != expected.len() {
            failures.push(format!(
                "{name}: metadata declares {} parameter(s) but the shader block has {} member(s).\n  metadata: {:?}\n  shader:   {:?}",
                expected.len(),
                actual.len(),
                expected.iter().map(|(n, _)| n).collect::<Vec<_>>(),
                actual.iter().map(|(n, _)| n).collect::<Vec<_>>(),
            ));
            continue;
        }
        for ((exp_name, exp_off), (act_name, act_off)) in expected.iter().zip(actual.iter()) {
            if exp_name != act_name || exp_off != act_off {
                failures.push(format!(
                    "{name}: parameter {exp_name} is written at offset {exp_off} but the shader reads {act_name} at offset {act_off}"
                ));
            }
        }
    }

    assert!(checked > 100, "only checked {checked} shaders with params");
    assert!(
        failures.is_empty(),
        "{} shader(s) disagree with the engine's parameter layout ({skipped_no_params} had no params):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// `text` without its comments: `//` to the line's end, `/* … */`.
fn without_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("//") {
            rest = after.find('\n').map_or("", |at| &after[at..]);
        } else if let Some(after) = rest.strip_prefix("/*") {
            rest = after.find("*/").map_or("", |at| &after[at + 2..]);
        } else {
            let mut chars = rest.chars();
            out.push(chars.next().expect("not empty"));
            rest = chars.as_str();
        }
    }
    out
}

/// Where `text` names `name` as a whole word.
fn named_at(text: &str, name: &str) -> Vec<usize> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(name)
        .filter(|(at, _)| {
            !text[..*at].chars().next_back().is_some_and(word)
                && !text[at + name.len()..].chars().next().is_some_and(word)
        })
        .map(|(at, _)| at)
        .collect()
}

/// The uses, anywhere in a shader, of its "keeper" outside a branch never
/// taken — each as the statement it stands in.
///
/// A keeper is the sum of every built-in a shader does not otherwise read,
/// made so that none is stripped from the block the engine fills by
/// position: told here by its naming the date together with the frame
/// count or the frame's time (no picture is made of the year plus the
/// frames drawn), or all four parts of the date at once — and whatever is
/// worked out from it. It belongs in a branch never taken, `if (uv.x <
/// -1.0) { … return; }` — one asked nothing more that could make it taken.
fn keeper_in_the_picture(source: &str) -> Vec<String> {
    let text = without_comments(source);
    let body = text.as_str();
    // The branches never taken, as ranges of `body`.
    let mut never: Vec<(usize, usize)> = Vec::new();
    for at in named_at(body, "if") {
        let Some(open) = body[at..].find('{').map(|i| at + i) else {
            continue;
        };
        // (However it is spaced: `if (uv.x < -1.0) {`, `… && uv.y < -1.0) {`.)
        let asked: String = body[at + 2..open].split_whitespace().collect();
        if !asked.starts_with("(uv.x<-1.0") || asked.contains("||") {
            continue;
        }
        let mut depth = 0_i32;
        for (i, c) in body[open..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                never.push((at, open + i));
                break;
            }
        }
    }
    let taken = |at: usize| !never.iter().any(|(from, to)| (*from..=*to).contains(&at));
    // What stands between two `;`: (where it starts, where its last brace
    // ends, its text) — a statement is what follows that brace.
    let mut chunks: Vec<(usize, usize, &str)> = Vec::new();
    let mut start = 0;
    for (at, _) in body.match_indices(';') {
        let chunk = &body[start..at];
        let cut = chunk.rfind(['{', '}']).map_or(0, |i| i + 1);
        chunks.push((start, cut, chunk));
        start = at + 1;
    }
    // A declaration's name and what it is made from.
    let declared = |statement: &str| -> Option<(String, String)> {
        let statement = statement.trim();
        let rest = ["float ", "vec2 ", "vec3 ", "vec4 "]
            .iter()
            .find_map(|kind| statement.strip_prefix(kind))?;
        let (name, from) = rest.split_once('=')?;
        let name = name.trim();
        (!name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_'))
            .then(|| (name.to_string(), from.to_string()))
    };
    let mut keepers: Vec<String> = Vec::new();
    for _ in 0..4 {
        for (start, cut, chunk) in &chunks {
            let Some((name, from)) = declared(&chunk[*cut..]) else {
                continue;
            };
            let a_sum = (from.contains("DATE.")
                && (from.contains("FRAMEINDEX") || from.contains("TIMEDELTA")))
                || ["DATE.x", "DATE.y", "DATE.z", "DATE.w"]
                    .iter()
                    .all(|part| from.contains(part));
            if taken(start + cut)
                && !keepers.contains(&name)
                && (a_sum || keepers.iter().any(|keeper| !named_at(&from, keeper).is_empty()))
            {
                keepers.push(name);
            }
        }
    }
    let mut found: Vec<String> = Vec::new();
    for (start, cut, chunk) in &chunks {
        let its_own = declared(&chunk[*cut..]).is_some_and(|(name, _)| keepers.contains(&name));
        let used = keepers.iter().any(|keeper| {
            named_at(chunk, keeper)
                .into_iter()
                .any(|at| taken(start + at) && !(its_own && at >= *cut))
        });
        if used {
            let said = chunk.split_whitespace().collect::<Vec<_>>().join(" ");
            let said = said.trim_start_matches(['{', '}', ' ']).to_string();
            if !found.contains(&said) {
                found.push(said);
            }
        }
    }
    found
}

/// No shipped shader lets its keeper into its picture. Seven did — added to
/// the colour times a millionth, or a hundred-millionth: "epsilon values
/// that don't visibly affect output". But the keeper holds the frame count
/// and the seconds of the day: a millionth of them is a fifth of white
/// after an hour at 60 frames a second, and a twelfth at the day's end. A
/// generator's black rose by the hour, and a test of one failed from
/// midnight (UTC) on.
#[test]
fn no_shader_adds_its_keeper_to_its_picture() {
    let mut found = Vec::new();
    for path in shader_paths() {
        if path.extension().and_then(|e| e.to_str()) != Some("fs") {
            continue;
        }
        let source = std::fs::read_to_string(&path).expect("a shader");
        for statement in keeper_in_the_picture(&source) {
            found.push(format!(
                "{}: {statement}",
                path.file_name().unwrap().to_string_lossy()
            ));
        }
    }
    assert!(
        found.is_empty(),
        "a keeper outside a branch never taken:\n{}",
        found.join("\n")
    );
}

/// The check itself sees a keeper added to a colour, one handed on through
/// another name, and leaves alone one kept in its branch, a clock that
/// reads the seconds, and a name that only looks like the keeper's.
#[test]
fn the_keeper_check_tells_a_keeper_in_the_picture_from_one_in_its_branch() {
    let added = "void main() {\n    float keep = (audio_level + TIMEDELTA + float(FRAMEINDEX)\n        + DATE.x + DATE.y + DATE.z + DATE.w) * 0.000001;\n    vec3 col = vec3(0.5);\n    fragColor = vec4(col + keep, 1.0); // tiny\n}\n";
    assert_eq!(keeper_in_the_picture(added), ["fragColor = vec4(col + keep, 1.0)"]);
    let handed_on = "void main() {\n    float timeSum = DATE.x + DATE.y + DATE.z + DATE.w;\n    float keep = timeSum * 1e-8;\n    fragColor = vec4(vec3(keep), 1.0);\n}\n";
    assert_eq!(keeper_in_the_picture(handed_on), ["fragColor = vec4(vec3(keep), 1.0)"]);
    let in_its_branch = "void main() {\n    float keep = DATE.x + DATE.y + DATE.z + DATE.w;\n    if (uv.x < -1.0) {\n        fragColor = vec4(keep);\n        return;\n    }\n    float keeper = 0.5;\n    fragColor = vec4(keeper);\n}\n";
    assert!(keeper_in_the_picture(in_its_branch).is_empty());
    let declared_in_it = "void main() {\n    if (uv.x < -1.0) {\n        float k = DATE.x + DATE.y + DATE.z + DATE.w;\n        fragColor = vec4(k);\n        return;\n    }\n    int k = 0;\n    k++;\n    fragColor = vec4(float(k));\n}\n";
    assert!(keeper_in_the_picture(declared_in_it).is_empty());
    let a_clock = "void main() {\n    float seconds = DATE.w;\n    fragColor = vec4(fract(seconds / 60.0));\n}\n";
    assert!(keeper_in_the_picture(a_clock).is_empty());
    let closely_written = "void main() {\n    float timeSum=DATE.x+DATE.y+DATE.z+DATE.w;\n    if (uv.x<-1.0) { fragColor=vec4(timeSum); return; }\n    fragColor = vec4(0.5);\n}\n";
    assert!(keeper_in_the_picture(closely_written).is_empty());
    // A branch that CAN be taken is no keeping place; nor is a question
    // asked of the keeper; and the frame count with the year is a keeper
    // though the rest of the date is not named.
    let taken_after_all = "void main() {\n    float keep = DATE.x + DATE.y + DATE.z + DATE.w;\n    if (uv.x < -1.0 || PASSINDEX == 0) {\n        fragColor = vec4(keep);\n        return;\n    }\n    fragColor = vec4(0.5);\n}\n";
    assert_eq!(keeper_in_the_picture(taken_after_all).len(), 1);
    let asked_of = "void main() {\n    float keep = DATE.x + DATE.y + DATE.z + DATE.w;\n    vec3 col = vec3(0.5);\n    if (keep > 0.0) { col += 0.1; }\n    fragColor = vec4(col, 1.0);\n}\n";
    assert_eq!(keeper_in_the_picture(asked_of).len(), 1);
    let the_year_and_the_frames = "float bias() {\n    float k = (float(FRAMEINDEX) + DATE.x) * 1e-6;\n    return k;\n}\nvoid main() {\n    fragColor = vec4(bias());\n}\n";
    assert_eq!(keeper_in_the_picture(the_year_and_the_frames), ["return k"]);
}
