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

fn module(source: &str) -> (Module, ModuleInfo) {
    module_with_capabilities(source, Capabilities::default())
}

fn module_with_capabilities(source: &str, capabilities: Capabilities) -> (Module, ModuleInfo) {
    let module = naga::front::wgsl::parse_str(source)
        .unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
    let info = Validator::new(ValidationFlags::all(), capabilities)
        .validate(&module)
        .unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
    (module, info)
}

fn check((module, info): &(Module, ModuleInfo)) -> Result<(), UniformityError> {
    validate(module, info)
}

fn compute(helpers: &str, body: &str) -> String {
    format!(
        "{RESOURCES}
        @group(0) @binding(1) var<storage, read_write> writable: array<u32>;
        var<workgroup> shared_values: array<u32, 8>;
        struct ComputeInput {{
            @builtin(workgroup_id) group: vec3u,
            @builtin(local_invocation_index) lane: u32,
        }}
        {helpers}
        @compute @workgroup_size(8) fn run(input: ComputeInput,
            @builtin(num_workgroups) count: vec3u,
            @builtin(global_invocation_id) global: vec3u,
            @builtin(local_invocation_id) local: vec3u) {{ {body} }}"
    )
}

#[test]
fn compute_group_inputs_and_uniform_loads_control_barriers() {
    let source = compute(
        "fn reduce(input: ComputeInput, count: vec3u) {
             if input.group.x < count.x && view.flags.x != 0u && settings[0] >= 0.0 {
                 if input.lane == 0u { shared_values[0] = 1u; }
                 let value = workgroupUniformLoad(&shared_values[input.group.y % 8u]);
                 if value != 0u { workgroupBarrier(); storageBarrier(); }
             }
         }",
        "reduce(input, count);",
    );
    check(&module(&source)).unwrap();
}

#[test]
fn compute_barriers_reject_varying_control_and_pointer_operands() {
    for test in [
        "input.lane",
        "global.x",
        "local.x",
        "writable[0]",
        "shared_values[0]",
    ] {
        for operation in [
            "workgroupBarrier()",
            "storageBarrier()",
            "workgroupUniformLoad(&shared_values[0])",
        ] {
            let body = if operation.starts_with("workgroupUniformLoad") {
                format!("if {test} == 0u {{ let _value = {operation}; }}")
            } else {
                format!("if {test} == 0u {{ {operation}; }}")
            };
            reject(&compute("", &body), operation.split('(').next().unwrap());
        }
    }
    let source = compute(
        "",
        "let _value = workgroupUniformLoad(&shared_values[input.lane]);",
    );
    let error = check(&module(&source)).unwrap_err();
    assert!(error.to_string().contains("uniform pointer"), "{error}");
}

#[test]
fn compute_texture_barrier_checks_control_flow() {
    let source = compute("", "if input.lane == 0u { textureBarrier(); }");
    let error = check(&module(&source)).unwrap_err();
    assert!(error.to_string().contains("textureBarrier"), "{error}");
    check(&module(&compute("", "textureBarrier();"))).unwrap();
}

#[test]
fn compute_reconvergence_and_loop_exit_uniformity() {
    let helper = "fn synchronize(flag: bool) { if flag { workgroupBarrier(); } }
                  fn exits(flag: bool) { if flag { return; } }";
    check(&module(&compute(
        helper,
        "
        if input.lane == 0u { shared_values[0] = 1u; }
        exits(input.lane == 0u);
        for (var i = 0u; i < input.lane; i++) { shared_values[input.lane] = i; }
        synchronize(input.group.x < count.x);
        workgroupBarrier();
    ",
    )))
    .unwrap();
    for body in [
        "synchronize(input.lane == 0u);",
        "if input.lane == 0u { synchronize(true); }",
        "if input.lane == 0u { return; } workgroupBarrier();",
        "loop { workgroupBarrier(); continuing { break if input.lane == 0u; } }",
        "loop { if input.lane == 0u { break; } storageBarrier(); break; }",
        "loop { if input.lane == 0u { continue; } workgroupBarrier(); break; }",
    ] {
        let source = compute(helper, body);
        let error = check(&module(&source)).expect_err(body);
        assert!(
            error.to_string().contains("uniform workgroup control flow"),
            "{error}"
        );
    }
}

fn reject(source: &str, operation: &str) {
    let error = check(&module(source)).expect_err(source);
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
    check(&module(&source)).unwrap();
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
    check(&module(&source)).unwrap();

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
fn analyzes_all_fragment_entries_and_uncalled_helpers() {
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
    check(&module(&source)).unwrap();
    source.push_str(
        "\n@fragment fn other(@location(0) uv: vec2f) -> @location(0) vec4f { return unused(uv); }",
    );
    reject(&source, "textureSample");

    let invalid = "fn unused(x: f32) -> f32 {
        if dpdx(x) > 0.0 { return dpdy(x); }
        return x;
    }";
    reject(&fragment(invalid, ""), "dpdy");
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
    check(&module(&fragment(helper, "color = sample_uv(uv, true);"))).unwrap();
}

#[test]
fn helper_returns_and_discards_rejoin_at_the_caller() {
    let helper = "fn early_return(uv: vec2f) -> f32 {
        if uv.x > 0.0 { return 0.0; }
        return 1.0;
    }";
    let body = "let choice = early_return(uv); color = textureSample(image, image_sampler, uv);";
    check(&module(&fragment(helper, body))).unwrap();
    let body = "if early_return(uv) > 0.0 { color = vec4f(fwidth(uv.x)); }";
    reject(&fragment(helper, body), "fwidth");

    let helpers = "fn kill() { discard; }
        fn conditional_kill(flag: bool) { if flag { kill(); } }";
    for call in [
        "if uv.x > 0.0 { kill(); }",
        "if uv.x > 0.0 { discard; }",
        "conditional_kill(uv.x > 0.0);",
        "kill();",
    ] {
        let body =
            format!("{call} color = textureSample(image, image_sampler, uv) + vec4f(dpdx(1.0));");
        check(&module(&fragment(helpers, &body))).unwrap();
    }
    let body = "kill(); if uv.x > 0.0 { color = vec4f(dpdx(uv.x)); }";
    reject(&fragment(helpers, body), "dpdx");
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
    check(&module(&fragment(helpers, body))).unwrap();

    let body = "
        var tracked = uv.x;
        if uv.y > 0.0 { tracked = 1.0; }
        assign(&tracked, 0.0);
        if tracked > 0.0 { color = vec4f(dpdx(uv.x)); }
        ";
    check(&module(&fragment(helpers, body))).unwrap();

    for body in [
        "var tracked = uv.x; if tracked > 0.0 { color = vec4f(dpdx(uv.x)); }",
        "var tracked = 0.0; if uv.x > 0.0 { tracked = 1.0; }
         if tracked > 0.0 { color = vec4f(dpdx(uv.x)); }",
        "var tracked = 0.0; assign(&tracked, uv.x);
         if tracked > 0.0 { color = vec4f(dpdx(uv.x)); }",
        "let before = read_state();
         write_state(uv.x); if read_state() > before { color = vec4f(dpdx(uv.x)); }",
        "if state > 0.0 { color = vec4f(dpdx(uv.x)); }",
        "write_state(1.0); if read_state() > 0.0 { color = vec4f(dpdx(uv.x)); }",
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
        "textureSample(image, image_sampler, vec2f(0.0)).r",
        "textureSampleBias(image, image_sampler, vec2f(0.0), 1.0).r",
        "textureSampleCompare(depth_image, depth_sampler, vec2f(0.0), 0.5)",
        "textureSampleLevel(image, image_sampler, vec2f(0.0), uv.y).r",
        "textureLoad(image, vec2i(0), i32(uv.y)).r",
        "f32(textureDimensions(image, u32(uv.y)).x)",
    ] {
        let body = format!("if {value} > 0.0 {{ color = vec4f(fwidth(uv.x)); }}");
        reject(&fragment("", &body), "fwidth");
    }
}

#[test]
fn writable_resources_taint_loads_with_uniform_operands() {
    let resources = "
        @group(3) @binding(8) var read_only: texture_storage_2d<r32float, read>;
        @group(3) @binding(9) var writable: texture_storage_2d<r32float, read_write>;
        @group(3) @binding(10) var<storage, read_write> buffer: array<f32>;
        fn load_image(tex: texture_storage_2d<r32float, read_write>) -> f32 {
            return textureLoad(tex, vec2i(0)).r;
        }
    ";
    for value in [
        "textureLoad(writable, vec2i(0)).r",
        "load_image(writable)",
        "buffer[0]",
    ] {
        let body = format!("if {value} > 0.0 {{ color = vec4f(dpdx(1.0)); }}");
        reject(&fragment(resources, &body), "dpdx");
    }
    for value in [
        "textureLoad(read_only, vec2i(0)).r",
        "textureLoad(image, vec2i(0), 0).r",
        "textureSampleLevel(image, image_sampler, vec2f(0.0), 0.0).r",
        "textureSampleGrad(image, image_sampler, vec2f(0.0), vec2f(0.0), vec2f(0.0)).r",
        "textureSampleCompareLevel(depth_image, depth_sampler, vec2f(0.0), 0.5)",
    ] {
        let body = format!("if {value} > 0.0 {{ color = vec4f(dpdx(1.0)); }}");
        check(&module(&fragment(resources, &body))).unwrap();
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
fn varying_exits_taint_loop_iterations_and_returns_taint_following_statements() {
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
        "loop {
            switch u32(uv.x) { case 0u: { continue; } default: {} }
            color = vec4f(dpdx(uv.x));
            break;
         }",
        "loop { if uv.x > 0.0 { return color; } break; }
         color = vec4f(dpdx(uv.x));",
        "switch u32(uv.x) { case 0u: { return color; } default: {} }
         color = vec4f(dpdx(uv.x));",
    ] {
        reject(&fragment("", body), "dpdx");
    }
}

#[test]
fn varying_breaks_rejoin_without_restoring_variable_uniformity() {
    for statement in [
        "var i = 0u; loop { i += 1u; if i >= stop { break; } }",
        "var i = 0u; loop { i += 1u; continuing { break if i >= stop; } }",
        "var i = 0u; switch stop { case 1u: { i = 1u; break; } default: { i = 2u; } }",
        "var i = 0u; switch view.flags.x {
            case 1u: { if stop == 1u { i = 1u; break; } i = 2u; }
            default: { i = 3u; }
        }",
    ] {
        let header = "let stop = select(1u, 2u, uv.x > 0.0);";
        let body = format!("{header} {statement} color = vec4f(dpdx(uv.x));");
        check(&module(&fragment("", &body))).unwrap();
        let body = format!("{header} {statement} if i > 0u {{ color = vec4f(dpdx(uv.x)); }}");
        reject(&fragment("", &body), "dpdx");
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
    check(&module(&source)).unwrap();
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
        let error = check(&module_with_capabilities(
            &shader("uv.x > 0.0"),
            capabilities,
        ))
        .expect_err(operation);
        assert!(error.to_string().contains(diagnostic), "{error}");
        check(&module_with_capabilities(
            &shader("view.flags.x != 0u"),
            capabilities,
        ))
        .unwrap();
    }
}

#[test]
fn subgroup_diagnostics_identify_the_scope_across_stages() {
    let capabilities =
        Capabilities::default() | Capabilities::SUBGROUP | Capabilities::SUBGROUP_BARRIER;
    for source in [
        compute(
            "",
            "if input.lane == 0u { let mask = subgroupBallot(true); }",
        ),
        compute("", "if input.lane == 0u { let sum = subgroupAdd(1u); }"),
        compute(
            "",
            "if input.lane == 0u { let first = subgroupBroadcastFirst(1u); }",
        ),
        // Naga limits barriers to compute-like stages.
        compute("", "if input.lane == 0u { subgroupBarrier(); }"),
        fragment("", "if uv.x > 0.0 { let sum = subgroupAdd(uv.y); }"),
    ] {
        let error = check(&module_with_capabilities(&source, capabilities)).unwrap_err();
        assert!(
            error.to_string().contains("uniform subgroup control flow"),
            "{error}"
        );
    }
}

#[test]
fn subgroup_relative_gathers_require_uniform_offsets() {
    let capabilities = Capabilities::default() | Capabilities::SUBGROUP;
    for (operation, operand) in [
        ("subgroupShuffleUp", "delta"),
        ("subgroupShuffleDown", "delta"),
        ("subgroupShuffleXor", "mask"),
    ] {
        let body = format!("color = vec4f({operation}(uv.x, view.flags.x));");
        let source = fragment("", &body);
        check(&module_with_capabilities(&source, capabilities)).unwrap();

        let source = source.replace("view.flags.x", "u32(uv.y)");
        let error = check(&module_with_capabilities(&source, capabilities)).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains(operation) && message.contains(operand),
            "{message}"
        );
        assert!(error.span().is_defined());
    }
    let source = fragment(
        "",
        "color = vec4f(subgroupShuffle(uv.x, u32(uv.y)) + subgroupBroadcast(uv.x, 0u));",
    );
    check(&module_with_capabilities(&source, capabilities)).unwrap();
}

#[test]
fn analyzes_a_straight_line_helper_with_512_local_assignments() {
    use std::fmt::Write as _;

    let mut helper = String::from("fn generated(value: u32) -> u32 {\n");
    for index in 0..512 {
        writeln!(helper, "var local_{index}: u32;").unwrap();
    }
    for index in 0..512 {
        writeln!(helper, "local_{index} = value + {index}u;").unwrap();
    }
    helper.push_str("return local_511;\n}");
    let source = fragment(&helper, "color = vec4f(f32(generated(u32(uv.x))));");
    check(&module(&source)).unwrap();
}

#[test]
fn analysis_work_is_bounded_across_helper_contexts() {
    use std::fmt::Write as _;

    const PARAMETERS: usize = 14;
    let names: Vec<_> = (0..PARAMETERS).map(|index| format!("p{index}")).collect();
    let parameters = names
        .iter()
        .map(|name| format!("{name}: f32"))
        .collect::<Vec<_>>()
        .join(", ");
    let arguments = names.join(", ");
    let mut helpers = format!(
        "fn step_0({parameters}) -> f32 {{ return {}; }}\n",
        names.join(" + ")
    );
    for index in 0..PARAMETERS {
        let mut varied = names.clone();
        varied[index] = "dpdx(1.0)".to_owned();
        writeln!(helpers, "fn step_{}({parameters}) -> f32 {{ return step_{index}({arguments}) + step_{index}({}); }}", index + 1, varied.join(", ")).unwrap();
    }
    let call = format!(
        "color = vec4f(step_{PARAMETERS}({}));",
        vec!["0.0"; PARAMETERS].join(", ")
    );
    for body in ["", &call] {
        let source = fragment(&helpers, body);
        let error = check(&module(&source)).unwrap_err();
        assert!(error.to_string().contains("analysis limit"), "{error}");
        assert!(error.span().is_defined());
    }
}
