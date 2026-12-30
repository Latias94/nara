use super::*;
pub(super) fn explain(code: &str) -> Outcome {
    if let Some(entry) = catalog::explain_code(code) {
        let text = format!(
            "{}: {}\n{}\n{}\n{}\n{}",
            entry.code, entry.title, entry.cause, entry.fix, entry.example, entry.doc_ref
        );
        return Ok(Report::new(json!(entry)).text(text));
    }
    let mut candidates: Vec<_> = catalog::all_explain_codes()
        .into_iter()
        .map(|e| e.code)
        .collect();
    candidates.sort();
    candidates.dedup();
    candidates.sort_by_cached_key(|s| args::distance(code, s));
    candidates.truncate(3);
    let mut r = Report::error(
        FailureKind::Usage,
        "nara.cli.invalid_arguments",
        format!(
            "unknown diagnostic '{code}' — did you mean '{}'?",
            candidates.join("', '")
        ),
    );
    r.data["suggestions"] = json!(candidates);
    Ok(r)
}
pub(super) fn scaffold(role: &str) -> Outcome {
    let source = match role {
        "2d" => {
            "fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {\n    return sampled * tint;\n}"
        }
        "3d" => {
            "fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {\n    return SurfaceOverrideOutput(input.base_color, input.world_normal, input.metallic,\n        0.5, input.ao, input.emissive, input.alpha_cutoff);\n}"
        }
        "post" => {
            "@group(0) @binding(0) var scene: texture_2d<f32>;\n@group(0) @binding(1) var linear_sampler: sampler;\n@fragment fn fs_main(@builtin(position) p: vec4f) -> @location(0) vec4f {\n    return textureSampleLevel(scene, linear_sampler, p.xy / vec2f(textureDimensions(scene)), 0.0);\n}"
        }
        "ui" => {
            "@vertex fn vs_main(@builtin(vertex_index) v: u32, @builtin(instance_index) i: u32) -> FretVertex {\n    return fret_quad_vertex(v, i, 0.0);\n}\n@fragment fn fs_main(input: FretVertex) -> @location(0) vec4f {\n    let item = fret_instances[input.instance];\n    return fret_target_color(vec4f(1.0) * fret_clip_coverage(input, item.clip));\n}"
        }
        _ => unreachable!(),
    };
    Ok(Report::new(json!({"role":role,"source":source})).text(source))
}
