//! Typed, single-output material DAGs for the Full PBR ABI v1. Outputs are sinks.
//! Texture slots 0/1 use group 3 bindings 4/5 and share sampler 6. Uniform parameters
//! use typed fields in documents and vec4 fields in raw IR, named `p{slot}` in binding 0. Callers supply a conservative
//! `Material3dOptions::vertex_bounds_padding` for animated displacement.
use nara_core::{Vec2, Vec3, Vec4};
use nara_render_frame::material::MAX_MATERIAL_PARAMETERS;
use std::collections::BTreeMap;
mod constants;
mod document;
mod emit;
pub use document::*;

pub const MAX_SHADER_NODES: usize = 256;
const _: () = assert!(crate::MATERIAL_3D_HOOK_ABI_VERSION == 1);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShaderValueType {
    Float,
    Vec2,
    Vec3,
    Vec4,
    Bool,
}
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(transparent)]
pub struct ShaderNodeId(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShaderPortRef {
    pub node: ShaderNodeId,
    #[serde(default)]
    pub output: u8,
}
impl From<ShaderNodeId> for ShaderPortRef {
    fn from(node: ShaderNodeId) -> Self {
        Self { node, output: 0 }
    }
}
use ShaderPortRef as Port;
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ShaderNodeOp {
    ConstFloat(f32),
    ConstVec2(Vec2),
    ConstVec3(Vec3),
    ConstVec4(Vec4),
    ConstBool(bool),
    Uv,
    WorldPos,
    WorldNormal,
    /// ABI v1 exposes world position but no camera-relative varying in the
    /// surface hook. Perspective subtraction can lose precision far from the
    /// origin. A vanishing direction falls back to the camera axis.
    ViewDir,
    Time,
    WindPhase,
    InstanceData,
    UniformParam(u32),
    Add(Port, Port),
    Sub(Port, Port),
    Mul(Port, Port),
    Div(Port, Port),
    Mix(Port, Port, Port),
    Clamp(Port, Port, Port),
    Saturate(Port),
    Smoothstep(Port, Port, Port),
    Pow(Port, Port),
    Sin(Port),
    Cos(Port),
    Dot(Port, Port),
    Cross(Port, Port),
    Normalize(Port),
    Length(Port),
    /// Schlick-style rim weight `(1 - saturate(dot(normal, view_dir))) ^ power`.
    Fresnel {
        normal: Port,
        view_dir: Port,
        power: Port,
    },
    Swizzle {
        value: Port,
        mask: String,
    },
    ComposeVec3(Port, Port, Port),
    ComposeVec4(Port, Port, Port, Port),
    Select {
        condition: Port,
        yes: Port,
        no: Port,
    },
    SampleTexture2d {
        slot: u8,
        uv: Port,
    },
    /// Linear RGB, scalar roughness and metallic, linear RGB emission, scalar
    /// normal-map strength (zero selects the geometric normal), and scalar opacity.
    SurfaceOutput {
        base_color: Port,
        roughness: Port,
        metallic: Port,
        emissive: Port,
        normal_strength: Port,
        alpha: Port,
    },
    VertexDisplaceOutput {
        world_offset: Port,
    },
}
#[derive(Default, Clone, Debug, PartialEq)]
pub struct ShaderGraphIr {
    pub nodes: BTreeMap<ShaderNodeId, ShaderNodeOp>,
}
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ShaderGraphError {
    #[error("material graph exceeds {MAX_SHADER_NODES} nodes")]
    TooManyNodes,
    #[error("expected one surface or displacement output, or one of each")]
    InvalidOutputs,
    #[error("missing node {0:?}")]
    MissingNode(ShaderNodeId),
    #[error("cycle at {0:?}")]
    Cycle(ShaderNodeId),
    #[error("invalid output port {0:?}")]
    InvalidPort(Port),
    #[error("incompatible input types at {0:?}")]
    TypeMismatch(ShaderNodeId),
    #[error("non-finite constant at {0:?}")]
    NonFinite(ShaderNodeId),
    #[error("invalid constant math domain at {0:?}")]
    InvalidDomain(ShaderNodeId),
    #[error("invalid texture or parameter slot at {0:?}")]
    InvalidSlot(ShaderNodeId),
    #[error("invalid swizzle at {0:?}")]
    InvalidSwizzle(ShaderNodeId),
    #[error("vertex displacement cannot read the view direction at {0:?}")]
    VertexViewDirection(ShaderNodeId),
    #[error("vertex displacement cannot read a uniform at {0:?} without parameter history")]
    DisplacementHistoryUnsupported(ShaderNodeId),
    #[error("invalid graph declaration: {0}")]
    Declaration(String),
    #[error("emitted hooks exceed the material source byte limit")]
    SourceLimit,
}
use ShaderGraphError as Error;
use ShaderNodeOp::*;
impl ShaderNodeOp {
    /// Output nodes terminate a stage and cannot supply another node's input.
    pub fn provides_output(&self, index: u8) -> bool {
        index == 0 && !matches!(self, SurfaceOutput { .. } | VertexDisplaceOutput { .. })
    }
    pub fn inputs(&self) -> Vec<Port> {
        match *self {
            Add(a, b) | Sub(a, b) | Mul(a, b) | Div(a, b) | Pow(a, b) | Dot(a, b) | Cross(a, b) => {
                vec![a, b]
            }
            Mix(a, b, c)
            | Clamp(a, b, c)
            | Smoothstep(a, b, c)
            | ComposeVec3(a, b, c)
            | Fresnel {
                normal: a,
                view_dir: b,
                power: c,
            }
            | Select {
                condition: a,
                yes: b,
                no: c,
            } => vec![a, b, c],
            ComposeVec4(a, b, c, d) => vec![a, b, c, d],
            Sin(a)
            | Cos(a)
            | Saturate(a)
            | Normalize(a)
            | Length(a)
            | Swizzle { value: a, .. }
            | SampleTexture2d { uv: a, .. }
            | VertexDisplaceOutput { world_offset: a } => vec![a],
            SurfaceOutput {
                base_color,
                roughness,
                metallic,
                emissive,
                normal_strength,
                alpha,
            } => vec![
                base_color,
                roughness,
                metallic,
                emissive,
                normal_strength,
                alpha,
            ],
            ConstFloat(_) | ConstVec2(_) | ConstVec3(_) | ConstVec4(_) | ConstBool(_) | Uv
            | WorldPos | WorldNormal | ViewDir | Time | WindPhase | InstanceData
            | UniformParam(_) => vec![],
        }
    }
    fn infer(
        &self,
        id: ShaderNodeId,
        args: &[ShaderValueType],
    ) -> Result<Option<ShaderValueType>, Error> {
        use ShaderValueType::*;
        let vector = |t| matches!(t, Vec2 | Vec3 | Vec4);
        let finite = match self {
            ConstFloat(x) => x.is_finite(),
            ConstVec2(x) => x.is_finite(),
            ConstVec3(x) => x.is_finite(),
            ConstVec4(x) => x.is_finite(),
            _ => true,
        };
        if !finite {
            return Err(Error::NonFinite(id));
        }
        match self {
            UniformParam(s) if *s as usize >= MAX_MATERIAL_PARAMETERS => {
                return Err(Error::InvalidSlot(id));
            }
            SampleTexture2d { slot, .. } if *slot >= 2 => return Err(Error::InvalidSlot(id)),
            _ => {}
        }
        Ok(Some(match (self, args) {
            (ConstFloat(_) | WindPhase | Time, []) => Float,
            (ConstBool(_), []) => Bool,
            (ConstVec2(_) | Uv, []) => Vec2,
            (ConstVec3(_) | WorldNormal | WorldPos | ViewDir, []) => Vec3,
            (ConstVec4(_) | InstanceData | UniformParam(_), []) => Vec4,
            (SampleTexture2d { .. }, [Vec2]) => Vec4,
            (Add(..) | Sub(..) | Mul(..) | Div(..) | Pow(..), [a, b]) if a == b && *a != Bool => *a,
            (Mul(..) | Div(..), [a, Float]) if vector(*a) => *a,
            (Mul(..), [Float, b]) if vector(*b) => *b,
            (Mix(..), [a, b, t]) if a == b && *a != Bool && (*t == Float || a == t) => *a,
            (Clamp(..) | Smoothstep(..), [a, b, c]) if a == b && a == c && *a != Bool => *a,
            (Sin(_) | Cos(_) | Saturate(_), [a]) if *a != Bool => *a,
            (Normalize(_), [a]) if vector(*a) => *a,
            (Length(_), [a]) if vector(*a) => Float,
            (Dot(..), [a, b]) if a == b && vector(*a) => Float,
            (Cross(..), [Vec3, Vec3]) => Vec3,
            (Fresnel { .. }, [Vec3, Vec3, Float]) => Float,
            (Swizzle { mask, .. }, [a]) if vector(*a) => {
                let width = match a {
                    Vec2 => 2,
                    Vec3 => 3,
                    _ => 4,
                };
                if !(1..=4).contains(&mask.len())
                    || ![b"xyzw", b"rgba"]
                        .iter()
                        .any(|letters| mask.bytes().all(|v| letters[..width].contains(&v)))
                {
                    return Err(Error::InvalidSwizzle(id));
                }
                [Float, Vec2, Vec3, Vec4][mask.len() - 1]
            }
            (ComposeVec3(..), [Float, Float, Float]) => Vec3,
            (ComposeVec4(..), [Float, Float, Float, Float]) => Vec4,
            (Select { .. }, [Bool, a, b]) if a == b => *a,
            (SurfaceOutput { .. }, [Vec3, Float, Float, Vec3, Float, Float])
            | (VertexDisplaceOutput { .. }, [Vec3]) => return Ok(None),
            _ => return Err(Error::TypeMismatch(id)),
        }))
    }
}
#[derive(Default)]
struct Plan {
    normalized: BTreeMap<ShaderNodeId, Vec<f32>>,
    order: Vec<ShaderNodeId>,
    types: BTreeMap<ShaderNodeId, Option<ShaderValueType>>,
    vertex: Option<ShaderNodeId>,
    surface: Option<ShaderNodeId>,
}
impl ShaderGraphIr {
    pub fn validate(&self) -> Result<(), Error> {
        self.plan().map(|_| ())
    }
    fn plan(&self) -> Result<Plan, Error> {
        self.typed_plan(None)
    }
    fn typed_plan(&self, uniforms: Option<&BTreeMap<u32, ShaderValueType>>) -> Result<Plan, Error> {
        if self.nodes.len() > MAX_SHADER_NODES {
            return Err(Error::TooManyNodes);
        }
        let mut plan = Plan::default();
        let mut visiting = std::collections::BTreeSet::new();
        // White = unseen, grey = visiting, black = typed. Explicit exit frames keep
        // adversarial chains off the call stack. Check disconnected nodes as well.
        for &root in self.nodes.keys() {
            let mut stack = vec![(root, false)];
            while let Some((id, exit)) = stack.pop() {
                if plan.types.contains_key(&id) {
                    continue;
                }
                let op = self.nodes.get(&id).ok_or(Error::MissingNode(id))?;
                let inputs = op.inputs();
                if !exit {
                    if !visiting.insert(id) {
                        return Err(Error::Cycle(id));
                    }
                    stack.push((id, true));
                    stack.extend(inputs.iter().rev().map(|p| (p.node, false)));
                    continue;
                }
                visiting.remove(&id);
                let args = inputs
                    .iter()
                    .map(|p| {
                        plan.types[&p.node]
                            .filter(|_| p.output == 0)
                            .ok_or(Error::InvalidPort(*p))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let ty = match (op, uniforms) {
                    (UniformParam(slot), Some(types)) => {
                        Some(*types.get(slot).ok_or(Error::InvalidSlot(id))?)
                    }
                    _ => op.infer(id, &args)?,
                };
                plan.types.insert(id, ty);
                plan.order.push(id);
                match op {
                    VertexDisplaceOutput { .. } if plan.vertex.replace(id).is_some() => {
                        return Err(Error::InvalidOutputs);
                    }
                    SurfaceOutput { .. } if plan.surface.replace(id).is_some() => {
                        return Err(Error::InvalidOutputs);
                    }
                    _ => {}
                }
            }
        }
        if plan.vertex.is_none() && plan.surface.is_none() {
            return Err(Error::InvalidOutputs);
        }
        if let Some(root) = plan.vertex
            && let Some(id) = self
                .live(root)
                .into_iter()
                .find(|id| matches!(self.nodes[id], ViewDir))
        {
            return Err(Error::VertexViewDirection(id));
        }
        self.validate_constants(&mut plan)?;
        Ok(plan)
    }
    fn live(&self, root: ShaderNodeId) -> std::collections::BTreeSet<ShaderNodeId> {
        let mut live = std::collections::BTreeSet::new();
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if live.insert(id) {
                stack.extend(self.nodes[&id].inputs().iter().map(|p| p.node));
            }
        }
        live
    }
}
