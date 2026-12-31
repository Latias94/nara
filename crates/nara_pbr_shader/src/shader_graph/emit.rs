use super::*;
use std::{collections::BTreeSet, fmt::Write};

impl ShaderValueType {
    fn wesl(self) -> &'static str {
        match self {
            Self::Float => "f32",
            Self::Vec2 => "vec2<f32>",
            Self::Vec3 => "vec3<f32>",
            Self::Vec4 => "vec4<f32>",
            Self::Bool => "bool",
        }
    }
}
// Shortest round-trip decimal can exceed Tint's representable range at
// f32::MAX. WESL also expands tiny literals into long decimal strings.
fn float(value: f32) -> String {
    if value == 0. {
        "0.0f".into()
    } else if !(1e-4..1e38).contains(&value.abs()) {
        format!("bitcast<f32>(0x{:08x}u)", value.to_bits())
    } else {
        format!("{value:?}f")
    }
}
fn vector<const N: usize>(values: [f32; N]) -> String {
    let args = if values.iter().all(|v| *v == values[0]) {
        float(values[0])
    } else {
        values.map(float).join(", ")
    };
    format!("vec{N}f({args})")
}

// Generate only the numeric overloads reachable from a hook. In WGSL both
// operands of select are evaluated, so sanitize inputs before the operation.
#[derive(Default)]
struct Helpers(BTreeMap<String, String>);
impl Helpers {
    fn normalize(&mut self, ty: ShaderValueType) -> String {
        let name = format!("graph_normalize{}", ty.width());
        let t = ty.wesl();
        self.0.entry(name.clone()).or_insert_with(|| {
            format!(
                r#"
fn {name}(input_value: {t}, fallback: {t}) -> {t} {{
    let bits = bitcast<{u}>(input_value) & {u}(0x7fffffffu);
    if (any(bits >= {u}(0x7f800000u))) {{ return fallback; }}
    if (any(bits >= {u}(0x5f800000u))) {{ return fallback; }}
    let large = any(bits >= {u}(0x5e800000u));
    let scale = select(1.0, bitcast<f32>(0x1f800000u), large);
    let scaled = select(input_value, {t}(0.0), bits < {u}(0x00800000u)) * scale;
    let v = select(scaled, {t}(0.0), (bitcast<{u}>(scaled) & {u}(0x7fffffffu)) < {u}(0x00800000u));
    let len2 = dot(v, v);
    if (len2 > {threshold} && (!large || len2 < 1.0)) {{
        let unit = v / sqrt(len2);
        return select(unit, {t}(0.0), (bitcast<{u}>(unit) & {u}(0x7fffffffu)) < {u}(0x00800000u));
    }}
    return fallback;
}}
"#,
                u = format!("vec{}<u32>", ty.width()),
                threshold = float(super::constants::NORMALIZE_MIN_LEN_SQ)
            )
        });
        name
    }
    fn smoothstep(&mut self, ty: ShaderValueType) -> String {
        let name = format!("graph_smooth{}", ty.width());
        let t = ty.wesl();
        self.0.entry(name.clone()).or_insert_with(|| {
            format!(
                r#"
fn {name}(edge0: {t}, edge1: {t}, x: {t}) -> {t} {{
    let half0 = edge0 * 0.5;
    let half1 = edge1 * 0.5;
    let half_span = half1 - half0;
    let degenerate = abs(half_span) <= {t}(5e-7);
    let safe_span = select(half_span, {t}(1.0), degenerate);
    let t = saturate((x * 0.5 - half0) / safe_span);
    return select(t * t * ({t}(3.0) - 2.0 * t), step(edge0, x), degenerate);
}}
"#
            )
        });
        name
    }

    fn fresnel(&mut self) -> &'static str {
        self.0.entry("graph_fresnel".into()).or_insert_with(|| {
            r#"
fn graph_fresnel(cosine: f32, exponent: f32) -> f32 {
    if (bitcast<u32>(cosine) & 0x7f800000u) == 0x7f800000u { return 0.0; }
    let base = 1.0 - saturate(cosine);
    if base == 0.0 { return 0.0; }
    let invalid = (bitcast<u32>(exponent) & 0x7f800000u) == 0x7f800000u;
    return pow(base, max(0.0, select(exponent, 5.0, invalid)));
}
"#
            .into()
        });
        "graph_fresnel"
    }

    fn power(&mut self, ty: ShaderValueType) -> String {
        let name = format!("graph_pow{}", ty.width());
        let t = ty.wesl();
        self.0.entry(name.clone()).or_insert_with(|| {
            format!(
                r#"
fn {name}(x: {t}, y: {t}) -> {t} {{
    let zero = {t}(0.0);
    let base = select(abs(x), {t}(1.0), x == zero);
    let magnitude = pow(base, y);
    let signed_value = select(magnitude, -magnitude, abs(y) % {t}(2.0) == {t}(1.0));
    let negative = select(zero, signed_value, trunc(y) == y);
    return select(select(magnitude, negative, x < zero), zero, x == zero);
}}
"#
            )
        });
        name
    }
}
impl ShaderGraphIr {
    /// Emits a self-contained `.3d.wesl` hook file. Each stage has its own CSE
    /// scope and reads only resources reachable from that stage's output.
    pub fn emit_wesl(&self) -> Result<String, Error> {
        self.emit_plan(self.plan()?, false)
            .map(|(source, _)| source)
    }
    pub(super) fn emit_plan(
        &self,
        plan: Plan,
        generated: bool,
    ) -> Result<(String, BTreeMap<usize, ShaderNodeId>), Error> {
        let mut offsets = Vec::new();
        let mut source = String::from("// Nara ShaderMaterial3d hook ABI v1\n");
        let mut textures = BTreeSet::new();
        let mut params = BTreeSet::new();
        let mut hooks = String::new();
        let mut helpers = Helpers::default();
        for root in [plan.vertex, plan.surface].into_iter().flatten() {
            let vertex = Some(root) == plan.vertex;
            let live = self.live(root);
            hooks.push_str(if vertex {
                "\nfn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {\n"
            } else {
                "\nfn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {\n"
            });
            let mut names = BTreeMap::new();
            let mut common = BTreeMap::new();
            for &id in plan.order.iter().filter(|id| live.contains(id)) {
                let op = &self.nodes[&id];
                match *op {
                    SampleTexture2d { slot, .. } => {
                        textures.insert(slot);
                    }
                    UniformParam(slot) => {
                        params.insert(slot);
                    }
                    _ => {}
                }
                let expr = match op {
                    Normalize(_) if plan.normalized.contains_key(&id) => {
                        let lanes = &plan.normalized[&id];
                        format!(
                            "vec{}f({})",
                            lanes.len(),
                            lanes
                                .iter()
                                .copied()
                                .map(float)
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    }
                    UniformParam(i) if generated => format!("material_parameters.p{i}"),
                    _ => op.expression(&names, vertex, &plan, &mut helpers),
                };
                if let Some(ty) = plan.types[&id] {
                    let name = common.entry(expr.clone()).or_insert_with(|| {
                        offsets.push((hooks.len(), id));
                        let name = format!("n{}", id.0);
                        writeln!(hooks, "    let {name}: {} = {expr};", ty.wesl()).unwrap();
                        name
                    });
                    names.insert(id, name.clone());
                } else {
                    offsets.push((hooks.len(), id));
                    writeln!(hooks, "    return {expr};").unwrap();
                }
            }
            hooks.push_str("}\n");
        }
        if !generated && !params.is_empty() {
            source.push_str("struct GraphParameters {\n");
            for slot in params {
                writeln!(source, "    p{slot}: vec4<f32>,").unwrap();
            }
            source
                .push_str("}\n@group(3) @binding(0) var<uniform> graph_params: GraphParameters;\n");
        }
        if !textures.is_empty() {
            for slot in textures {
                writeln!(
                    source,
                    "@group(3) @binding({}) var graph_tex{slot}: texture_2d<f32>;",
                    4 + slot
                )
                .unwrap();
            }
            source.push_str("@group(3) @binding(6) var graph_sampler: sampler;\n");
        }
        for helper in helpers.0.values() {
            source.push_str(helper);
        }
        // Preserve each emitted instruction's original node, including sink returns.
        let mut lines = BTreeMap::new();
        let mut line = source.lines().count() + 1;
        let mut previous = 0;
        for (offset, id) in offsets {
            line += hooks[previous..offset]
                .bytes()
                .filter(|&b| b == b'\n')
                .count();
            lines.insert(line, id);
            previous = offset;
        }
        source.push_str(&hooks);
        if source.len() > crate::material3d::MAX_MATERIAL_3D_SOURCE_BYTES {
            return Err(Error::SourceLimit);
        }
        Ok((source, lines))
    }
}
impl ShaderNodeOp {
    fn expression(
        &self,
        names: &BTreeMap<ShaderNodeId, String>,
        vertex: bool,
        plan: &Plan,
        helpers: &mut Helpers,
    ) -> String {
        let ty = |p: Port| plan.types[&p.node].expect("typed input");
        let n = |p: Port| &names[&p.node];
        let call = |name: &str| {
            format!(
                "{name}({})",
                self.inputs()
                    .into_iter()
                    .map(|p| n(p).as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        match *self {
            ConstFloat(v) => float(v),
            ConstBool(v) => v.to_string(),
            ConstVec2(v) => vector(v.to_array()),
            ConstVec3(v) => vector(v.to_array()),
            ConstVec4(v) => vector(v.to_array()),
            Uv => "input.uv0".into(),
            WorldPos => "input.world_position".into(),
            WorldNormal => "input.world_normal".into(),
            ViewDir => format!(
                concat!(
                    "{}(select(-view.forward.xyz, ",
                    "(view.eye.xyz - view.camera_world_origin.xyz) - input.camera_relative, view.eye.w != 0.0), -view.forward.xyz)"
                ),
                helpers.normalize(ShaderValueType::Vec3)
            ),
            Time => "input.time_seconds".into(),
            WindPhase if vertex => "input.wind_motion.x".into(),
            WindPhase => "view.globals.wind_motion.x".into(),
            InstanceData => "input.instance_custom".into(),
            UniformParam(i) => format!("graph_params.p{i}"),
            Add(a, b) => format!("{} + {}", n(a), n(b)),
            Sub(a, b) => format!("{} - {}", n(a), n(b)),
            Mul(a, b) => format!("{} * {}", n(a), n(b)),
            Div(a, b) => {
                let t = ty(b).wesl();
                let divisor = n(b);
                format!(
                    "{} / select({divisor}, {t}(1.0), {divisor} == {t}(0.0))",
                    n(a)
                )
            }
            Mix(..) => call("mix"),
            Clamp(x, lo, hi) => format!(
                "clamp({}, min({1}, {2}), max({1}, {2}))",
                n(x),
                n(lo),
                n(hi)
            ),
            Saturate(_) => call("saturate"),
            // Names already reflect common subexpression elimination in this stage.
            Smoothstep(a, b, x) if n(a) == n(b) => format!("step({}, {})", n(a), n(x)),
            Smoothstep(a, ..) => call(&helpers.smoothstep(ty(a))),
            Pow(a, _) => call(&helpers.power(ty(a))),
            Sin(_) => call("sin"),
            Cos(_) => call("cos"),
            Dot(..) => call("dot"),
            Cross(..) => call("cross"),
            Normalize(a) => format!(
                "{}({}, {}(0.0))",
                helpers.normalize(ty(a)),
                n(a),
                ty(a).wesl()
            ),
            Length(_) => call("length"),
            Fresnel {
                normal,
                view_dir,
                power,
            } => format!(
                "{}(dot({}, {}), {})",
                helpers.fresnel(),
                n(normal),
                n(view_dir),
                n(power)
            ),
            Swizzle { value, ref mask } => format!("{}.{mask}", n(value)),
            ComposeVec3(..) => call("vec3f"),
            ComposeVec4(..) => call("vec4f"),
            Select { condition, yes, no } => {
                format!("select({}, {}, {})", n(no), n(yes), n(condition))
            }
            SampleTexture2d { slot, uv } if vertex => format!(
                "textureSampleLevel(graph_tex{slot}, graph_sampler, {}, 0.0)",
                n(uv)
            ),
            SampleTexture2d { slot, uv } => {
                format!("textureSample(graph_tex{slot}, graph_sampler, {})", n(uv))
            }
            VertexDisplaceOutput { world_offset } => format!(
                "VertexDisplacement({}, input.world_normal, input.world_tangent)",
                n(world_offset)
            ),
            SurfaceOutput {
                base_color,
                roughness,
                metallic,
                emissive,
                normal_strength,
                alpha,
            } => format!(
                concat!(
                    "SurfaceOverrideOutput(vec4f({}, {}),\n",
                    "        {}(mix(input.geometric_normal, input.world_normal, {}), input.geometric_normal),\n",
                    "        {}, {}, input.ao, {}, input.alpha_cutoff)"
                ),
                n(base_color),
                n(alpha),
                helpers.normalize(ShaderValueType::Vec3),
                n(normal_strength),
                n(metallic),
                n(roughness),
                n(emissive)
            ),
        }
    }
}
