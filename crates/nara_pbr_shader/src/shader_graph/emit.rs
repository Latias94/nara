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
impl ShaderGraphIr {
    /// Emits a self-contained `.3d.wesl` hook file. Each stage has its own CSE
    /// scope and reads only resources reachable from that stage's output.
    pub fn emit_wesl(&self) -> Result<String, Error> {
        let plan = self.plan()?;
        let mut source = String::from("// Nara Material3d hook ABI v1\n");
        let mut textures = BTreeSet::new();
        let mut params = BTreeSet::new();
        let mut hooks = String::new();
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
                let expr = op.expression(&names, vertex);
                if let Some(ty) = plan.types[&id] {
                    let name = common.entry(expr.clone()).or_insert_with(|| {
                        let name = format!("n{}", id.0);
                        writeln!(hooks, "    let {name}: {} = {expr};", ty.wesl()).unwrap();
                        name
                    });
                    names.insert(id, name.clone());
                } else {
                    writeln!(hooks, "    return {expr};").unwrap();
                }
            }
            hooks.push_str("}\n");
        }
        if !params.is_empty() {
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
        source.push_str(&hooks);
        if source.len() > crate::material3d::MAX_MATERIAL_3D_SOURCE_BYTES {
            return Err(Error::SourceLimit);
        }
        Ok(source)
    }
}
impl ShaderNodeOp {
    fn expression(&self, names: &BTreeMap<ShaderNodeId, String>, vertex: bool) -> String {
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
            ConstFloat(v) => format!("{v:?}f"),
            ConstBool(v) => v.to_string(),
            ConstVec2(v) => format!("vec2f({:?}f, {:?}f)", v.x, v.y),
            ConstVec3(v) => format!("vec3f({:?}f, {:?}f, {:?}f)", v.x, v.y, v.z),
            ConstVec4(v) => format!("vec4f({:?}f, {:?}f, {:?}f, {:?}f)", v.x, v.y, v.z, v.w),
            Uv => "input.uv0".into(),
            WorldPos => "input.world_position".into(),
            WorldNormal => "input.world_normal".into(),
            ViewDir => concat!(
                "normalize(select(-view.forward.xyz, ",
                "view.camera_world_origin.xyz - input.world_position, view.eye.w != 0.0))"
            )
            .into(),
            Time => "input.time_seconds".into(),
            WindPhase if vertex => "input.wind_motion.x".into(),
            WindPhase => "view.globals.wind_motion.x".into(),
            InstanceData => "input.instance_custom".into(),
            UniformParam(i) => format!("graph_params.p{i}"),
            Add(a, b) => format!("{} + {}", n(a), n(b)),
            Sub(a, b) => format!("{} - {}", n(a), n(b)),
            Mul(a, b) => format!("{} * {}", n(a), n(b)),
            Div(a, b) => format!("{} / {}", n(a), n(b)),
            Mix(..) => call("mix"),
            Clamp(..) => call("clamp"),
            Saturate(_) => call("saturate"),
            Smoothstep(..) => call("smoothstep"),
            Pow(..) => call("pow"),
            Sin(_) => call("sin"),
            Cos(_) => call("cos"),
            Dot(..) => call("dot"),
            Cross(..) => call("cross"),
            Normalize(_) => call("normalize"),
            Length(_) => call("length"),
            Fresnel {
                normal,
                view_dir,
                power,
            } => format!(
                "pow(1.0 - saturate(dot({}, {})), {})",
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
                    "        normalize(mix(input.geometric_normal, input.world_normal, {})),\n",
                    "        {}, {}, input.ao, {}, input.alpha_cutoff)"
                ),
                n(base_color),
                n(alpha),
                n(normal_strength),
                n(metallic),
                n(roughness),
                n(emissive)
            ),
        }
    }
}
