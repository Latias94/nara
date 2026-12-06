use naga::valid::{Capabilities, ValidationFlags, Validator};

use super::*;

const RESOURCES: &str = "
struct View { flags: vec4u }
struct Parameters { level: f32, index: u32 }
@group(0) @binding(0) var<uniform> view: View;
@group(3) @binding(0) var<uniform> material_parameters: Parameters;
@group(3) @binding(1) var<storage, read> settings: array<f32>;
@group(3) @binding(4) var image: texture_2d<f32>;
@group(3) @binding(5) var image_sampler: sampler;
@group(3) @binding(6) var depth_image: texture_depth_2d;
@group(3) @binding(7) var depth_sampler: sampler_comparison;
";

fn fragment(helpers: &str, body: &str) -> String {
    format!(
        "{RESOURCES}\n{helpers}\n@fragment
fn shade(@location(0) uv: vec2f) -> @location(0) vec4f {{
    var color = vec4f(0.0);
    {body}
    return color;
}}"
    )
}

fn module(source: &str) -> Module {
    module_with_capabilities(source, Capabilities::default())
}

fn module_with_capabilities(source: &str, capabilities: Capabilities) -> Module {
    let module = naga::front::wgsl::parse_str(source)
        .unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
    Validator::new(ValidationFlags::all(), capabilities)
        .validate(&module)
        .unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
    module
}

fn reject(source: &str, operation: &str) {
    let error = validate(&module(source)).expect_err(source);
    assert!(error.to_string().contains(operation), "{error}");
    let span = error
        .span()
        .to_range()
        .expect("operation has a source span");
    assert!(source[span].starts_with(operation), "{error}");
}

#[test]
fn rejects_implicit_samples_and_derivatives_in_divergent_branches() {
    for (operation, assignment) in [
        (
            "textureSample",
            "color = textureSample(image, image_sampler, uv);",
        ),
        (
            "textureSampleBias",
            "color = textureSampleBias(image, image_sampler, uv, 1.0);",
        ),
        (
            "textureSampleCompare",
            "color = vec4f(textureSampleCompare(depth_image, depth_sampler, uv, 0.5));",
        ),
        ("dpdx", "color = vec4f(dpdx(uv.x));"),
        ("dpdy", "color = vec4f(dpdy(uv.x));"),
        ("fwidth", "color = vec4f(fwidth(uv.x));"),
        ("dpdxFine", "color = vec4f(dpdxFine(uv.x));"),
        ("dpdyCoarse", "color = vec4f(dpdyCoarse(uv.x));"),
        ("fwidthFine", "color = vec4f(fwidthFine(uv.x));"),
    ] {
        for body in [
            format!("if uv.x > 0.0 {{ {assignment} }}"),
            format!("switch u32(uv.x) {{ case 0u, 1u: {{ {assignment} }} default: {{}} }}"),
            format!("loop {{ if uv.x > 0.0 {{ break; }} {assignment} break; }}"),
            format!("if uv.x > 0.0 {{ discard; }} {assignment}"),
            format!("if uv.x > 0.0 {{ return color; }} {assignment}"),
        ] {
            reject(&fragment("", &body), operation);
        }
    }
}

#[test]
fn accepts_explicit_lod_gradients_comparisons_and_texel_loads_in_divergent_flow() {
    let source = fragment(
        "",
        "
        let dx = dpdx(uv);
        let dy = dpdy(uv);
        if uv.x > 0.0 {
            color = textureSampleLevel(image, image_sampler, uv, uv.y);
            color += textureSampleGrad(image, image_sampler, uv, dx, dy);
            color += vec4f(textureSampleCompareLevel(depth_image, depth_sampler, uv, 0.5));
            color += textureLoad(image, vec2i(uv), i32(uv.y));
        }
        color += textureSample(image, image_sampler, uv);
        ",
    );
    validate(&module(&source)).unwrap();
}

#[test]
fn accepts_uniform_buffer_read_only_storage_and_constants_as_control_inputs() {
    let source = fragment(
        "const LIMIT: f32 = 1.0; override BIAS: f32 = 0.0;",
        "
        let slot = material_parameters.index % arrayLength(&settings);
        if view.flags.x != 0u && settings[slot] > LIMIT + BIAS {
            color = textureSample(image, image_sampler, uv);
        }
        if material_parameters.level > 0.0 {
            color += vec4f(dpdx(uv.x));
        }
        ",
    );
    validate(&module(&source)).unwrap();

    for value in ["settings[u32(uv.x)]", "f32(view.flags[u32(uv.x)])"] {
        let body = format!("if {value} > 0.0 {{ color = vec4f(dpdx(uv.x)); }}");
        reject(&fragment("", &body), "dpdx");
    }
}

#[test]
fn all_fragment_inputs_are_non_uniform() {
    for (binding, condition) in [
        ("@location(0) input: f32", "input > 0.0"),
        ("@location(0) @interpolate(flat) input: u32", "input == 0u"),
        ("@builtin(position) input: vec4f", "input.x > 0.0"),
        ("@builtin(front_facing) input: bool", "input"),
        ("@builtin(sample_index) input: u32", "input == 0u"),
        ("@builtin(sample_mask) input: u32", "input == 0u"),
    ] {
        reject(
            &format!(
                "@fragment fn shade({binding}) -> @location(0) f32 {{
                    if {condition} {{ return dpdx(1.0); }}
                    return 0.0;
                }}"
            ),
            "dpdx",
        );
    }
}

#[test]
fn analyzes_all_fragment_entries_and_only_reachable_functions() {
    let unreachable = "fn unused(uv: vec2f) -> vec4f {
        if uv.x > 0.0 { return textureSample(image, image_sampler, uv); }
        return vec4f(0.0);
    }";
    let mut source = fragment(unreachable, "");
    source.push_str(
        "\n@vertex fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
            return vec4f(f32(index));
        }",
    );
    validate(&module(&source)).unwrap();
    source.push_str(
        "\n@fragment fn other(@location(0) uv: vec2f) -> @location(0) vec4f { return unused(uv); }",
    );
    reject(&source, "textureSample");
}

#[test]
fn analyzes_helper_control_and_argument_contexts_independently() {
    let helper = "fn sample_uv(uv: vec2f, enabled: bool) -> vec4f {
        if enabled { return textureSample(image, image_sampler, uv); }
        return vec4f(0.0);
    }";
    for later_call in [
        "if uv.x > 0.0 { color += sample_uv(uv, true); }",
        "color += sample_uv(uv, uv.x > 0.0);",
    ] {
        let body = format!("color = sample_uv(uv, true); {later_call}");
        reject(&fragment(helper, &body), "textureSample");
    }
    validate(&module(&fragment(helper, "color = sample_uv(uv, true);"))).unwrap();
}

#[test]
fn helper_returns_rejoin_and_helper_discards_taint_the_caller() {
    let helper = "fn early_return(uv: vec2f) -> f32 {
        if uv.x > 0.0 { return 0.0; }
        return 1.0;
    }";
    let body = "let choice = early_return(uv); color = textureSample(image, image_sampler, uv);";
    validate(&module(&fragment(helper, body))).unwrap();
    let body = "if early_return(uv) > 0.0 { color = vec4f(fwidth(uv.x)); }";
    reject(&fragment(helper, body), "fwidth");

    let helpers = "fn kill() { discard; }
        fn conditional_kill(flag: bool) { if flag { kill(); } }";
    let body = "conditional_kill(uv.x > 0.0); color = textureSample(image, image_sampler, uv);";
    reject(&fragment(helpers, body), "textureSample");
    let body =
        "conditional_kill(view.flags.x != 0u); color = textureSample(image, image_sampler, uv);";
    validate(&module(&fragment(helpers, body))).unwrap();
}

#[test]
fn loads_are_snapshots_and_stores_taint_local_private_and_pointer_values() {
    let helpers = "var<private> state: f32 = 0.0;
        fn read_state() -> f32 { return state; }
        fn write_state(value: f32) { state = value; }
        fn assign(destination: ptr<function, f32>, value: f32) { *destination = value; }";
    let body = "
        var tracked = 0.0;
        let saved = tracked;
        assign(&tracked, uv.x);
        if saved > 0.0 { color = vec4f(dpdx(uv.x)); }
        ";
    validate(&module(&fragment(helpers, body))).unwrap();

    let body = "
        var tracked = uv.x;
        if uv.y > 0.0 { tracked = 1.0; }
        assign(&tracked, 0.0);
        if tracked > 0.0 { color = vec4f(dpdx(uv.x)); }
        ";
    validate(&module(&fragment(helpers, body))).unwrap();

    for body in [
        "var tracked = uv.x; if tracked > 0.0 { color = vec4f(dpdx(uv.x)); }",
        "var tracked = 0.0; if uv.x > 0.0 { tracked = 1.0; }
         if tracked > 0.0 { color = vec4f(dpdx(uv.x)); }",
        "var tracked = 0.0; assign(&tracked, uv.x);
         if tracked > 0.0 { color = vec4f(dpdx(uv.x)); }",
        "let before = read_state();
         write_state(uv.x); if read_state() > before { color = vec4f(dpdx(uv.x)); }",
        "if uv.x > 0.0 { write_state(1.0); }
         if state > 0.0 { color = vec4f(dpdx(uv.x)); }",
        "var tracked = vec2f(0.0); tracked[u32(uv.x)] = 1.0;
         if tracked.x > 0.0 { color = vec4f(dpdx(uv.x)); }",
    ] {
        reject(&fragment(helpers, body), "dpdx");
    }
}

#[test]
fn image_and_derivative_results_can_taint_following_control() {
    for value in [
        "dpdy(1.0)",
        "textureSample(image, image_sampler, uv).r",
        "textureSampleLevel(image, image_sampler, vec2f(0.0), uv.y).r",
        "textureLoad(image, vec2i(0), i32(uv.y)).r",
        "f32(textureDimensions(image, u32(uv.y)).x)",
    ] {
        let body = format!("if {value} > 0.0 {{ color = vec4f(fwidth(uv.x)); }}");
        reject(&fragment("", &body), "fwidth");
    }
}

#[test]
fn loop_facts_propagate_over_multiple_back_edges() {
    let source = fragment(
        "var<private> seed: f32;",
        "
        var previous = 0.0;
        var older = 0.0;
        for (var iteration = 0u; iteration < view.flags.x; iteration += 1u) {
            if older > 0.0 { color = vec4f(dpdx(uv.x)); }
            older = previous;
            previous = seed;
            seed = uv.y;
        }
        ",
    );
    reject(&source, "dpdx");
}

#[test]
fn varying_exits_taint_loop_continuing_back_edge_and_following_statements() {
    for body in [
        "loop {
            if uv.x > 0.0 { break; }
            continuing { color = vec4f(dpdx(uv.x)); break if view.flags.x != 0u; }
         }",
        "loop {
            if uv.x > 0.0 { continue; }
            continuing { color = vec4f(dpdx(uv.x)); break if view.flags.x != 0u; }
         }",
        "loop {
            color = vec4f(dpdx(uv.x));
            continuing { break if uv.y > 0.0; }
         }",
        "loop { continuing { break if uv.y > 0.0; } }
         color = vec4f(dpdx(uv.x));",
        "switch u32(uv.x) { case 0u: { break; } default: {} }
         color = vec4f(dpdx(uv.x));",
        "switch u32(uv.x) { case 0u: { return color; } default: {} }
         color = vec4f(dpdx(uv.x));",
    ] {
        reject(&fragment("", body), "dpdx");
    }
}

#[test]
fn loop_and_switch_keep_uniform_jumps_at_their_targets() {
    let source = fragment(
        "",
        "
        for (var iteration = 0u; iteration < view.flags.x; iteration += 1u) {
            switch iteration { case 0u: { break; } default: {} }
            if iteration == 1u { continue; }
            color += textureSample(image, image_sampler, uv);
        }
        color += vec4f(dpdx(uv.x));
        ",
    );
    validate(&module(&source)).unwrap();
}

#[test]
fn subgroup_statements_require_uniform_control() {
    for (operation, diagnostic) in [
        ("subgroupBallot(uv.y > 0.0).x", "subgroupBallot"),
        ("subgroupAdd(uv.y)", "subgroup operation"),
        ("subgroupBroadcastFirst(uv.y)", "subgroup operation"),
    ] {
        let shader = |condition| {
            fragment(
                "",
                &format!("if {condition} {{ color = vec4f(f32({operation})); }}"),
            )
        };
        let capabilities = Capabilities::default() | Capabilities::SUBGROUP;
        let error = validate(&module_with_capabilities(
            &shader("uv.x > 0.0"),
            capabilities,
        ))
        .expect_err(operation);
        assert!(error.to_string().contains(diagnostic), "{error}");
        validate(&module_with_capabilities(
            &shader("view.flags.x != 0u"),
            capabilities,
        ))
        .unwrap();
    }
}

#[test]
fn baseline_wgsl_validation_reports_the_operation_and_fix() {
    use super::super::wgsl::validate_wgsl;

    let source = fragment(
        "",
        "if uv.x > 0.0 { color = textureSample(image, image_sampler, uv); }",
    );
    let error = validate_wgsl(&module(&source), &source).unwrap_err();
    assert!(
        error.contains("requires uniform fragment control flow"),
        "{error}"
    );
    assert!(
        error.contains("textureSampleLevel or textureSampleGrad"),
        "{error}"
    );
    assert!(error.contains("WGSL line"), "{error}");
}

#[cfg(feature = "shader-wesl")]
#[test]
fn assembled_wesl_reports_the_exact_imported_operation_line() {
    use super::super::wesl::{WeslSource, lower_wesl};

    let entry = WeslSource::new(
        "fx/surface.3d.wesl",
        "import super::details::shade;\nfn hook(uv: vec2f) -> f32 { return shade(uv); }",
    );
    let lowered = lower_wesl(entry, |path, _| {
        assert_eq!(path, "fx/details.wesl");
        Ok("// Imported helper.\nfn shade(uv: vec2f) -> f32 {\n    let dx = dpdx(uv.x);\n    @if(DISABLED) let unused = dpdx(uv.y);\n\n    if uv.x > 0.0 {\n        return dx + dpdx(uv.y);\n    }\n    return dx;\n}".into())
    })
    .unwrap();
    let prefix =
        "@fragment fn main(@location(0) uv: vec2f) -> @location(0) f32 { return hook(uv); }\n";
    let source = format!("{prefix}{}", lowered.wgsl());
    let module = lowered.parse_assembled(&source, prefix.len()).unwrap();
    let error = lowered
        .validate_assembled(&module, &source, prefix.len())
        .unwrap_err();
    assert!(error.contains("fx/details.wesl:7:21"), "{error}");
    assert!(
        error.contains("dpdx requires uniform fragment control flow"),
        "{error}"
    );
}
