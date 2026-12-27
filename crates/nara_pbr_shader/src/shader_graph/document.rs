//! Subgraphs share one namespace of stable node IDs and slots.
use super::*;
use crate::{Material3dOptions, MaterialLayoutTier};
use nara_render_frame::material::{
    MaterialParameterLayout, MaterialParameterValue as Value, MaterialUniformField,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Deserialize stable ID tables without accepting last-writer-wins duplicates.
/// Both authoring formats cap individual node tables at 256 entries.
pub fn deserialize_graph_map<'de, D, K, V>(deserializer: D) -> Result<BTreeMap<K, V>, D::Error>
where
    D: serde::Deserializer<'de>,
    K: Deserialize<'de> + Ord,
    V: Deserialize<'de>,
{
    struct Table<K, V>(std::marker::PhantomData<(K, V)>);
    impl<'de, K: Deserialize<'de> + Ord, V: Deserialize<'de>> serde::de::Visitor<'de> for Table<K, V> {
        type Value = BTreeMap<K, V>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a bounded graph table with unique IDs")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            use serde::de::Error;
            let mut result = BTreeMap::new();
            while let Some(key) = map.next_key()? {
                if result.len() == MAX_SHADER_NODES {
                    return Err(A::Error::custom("graph table exceeds 256 entries"));
                }
                if result.insert(key, map.next_value()?).is_some() {
                    return Err(A::Error::custom("duplicate graph ID"));
                }
            }
            Ok(result)
        }
    }
    deserializer.deserialize_map(Table(std::marker::PhantomData))
}

pub type ShaderGraphNode = ShaderNodeOp;
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub enum ShaderGraphDomain {
    Surface3d,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum ShaderGraphTier {
    FullPbr,
    LeanPbr,
    UnlitCustom,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub enum ShaderDefault {
    Float(f32),
    Vec2(Vec2),
    Vec3(Vec3),
    Vec4(Vec4),
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShaderParameter {
    pub slot: u32,
    pub default: ShaderDefault,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShaderTexture {
    pub slot: u8,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShaderGraphDocument {
    pub schema: u32,
    pub domain: ShaderGraphDomain,
    pub tier: ShaderGraphTier,
    #[serde(default)]
    pub vertex_bounds_padding: f32,
    #[serde(default)]
    #[serde(deserialize_with = "deserialize_graph_map")]
    pub parameters: BTreeMap<String, ShaderParameter>,
    #[serde(default)]
    #[serde(deserialize_with = "deserialize_graph_map")]
    pub textures: BTreeMap<String, ShaderTexture>,
    #[serde(default)]
    pub subgraphs: BTreeSet<String>,
    #[serde(deserialize_with = "deserialize_graph_map")]
    pub nodes: BTreeMap<ShaderNodeId, ShaderGraphNode>,
}

pub struct LoweredShaderGraph {
    pub source: String,
    pub source_lines: BTreeMap<usize, ShaderNodeId>,
    pub layout: Option<MaterialParameterLayout>,
    pub options: Material3dOptions,
}
type Declarations = (
    BTreeMap<u32, ShaderValueType>,
    Option<MaterialParameterLayout>,
    BTreeSet<u8>,
);
impl ShaderGraphDocument {
    /// Normalize before emitting literals as well as before hashing.
    pub fn normalize(&mut self) {
        fn zero(v: &mut f32) {
            if *v == 0.0 {
                *v = 0.0
            }
        }
        zero(&mut self.vertex_bounds_padding);
        for p in self.parameters.values_mut() {
            match &mut p.default {
                ShaderDefault::Float(x) => zero(x),
                ShaderDefault::Vec2(v) => v.as_mut().iter_mut().for_each(zero),
                ShaderDefault::Vec3(v) => v.as_mut().iter_mut().for_each(zero),
                ShaderDefault::Vec4(v) => v.as_mut().iter_mut().for_each(zero),
            }
        }
        for op in self.nodes.values_mut() {
            match op {
                ConstFloat(x) => zero(x),
                ConstVec2(v) => v.as_mut().iter_mut().for_each(zero),
                ConstVec3(v) => v.as_mut().iter_mut().for_each(zero),
                ConstVec4(v) => v.as_mut().iter_mut().for_each(zero),
                _ => {}
            }
        }
    }
    /// Check a single file's declarations before resolving cross-file node references.
    pub fn validate_declarations(&self) -> Result<(), Error> {
        self.declarations().map(|_| ())
    }
    fn declarations(&self) -> Result<Declarations, Error> {
        let invalid = |msg: &str| Error::Declaration(msg.into());
        let mut types = BTreeMap::new();
        let mut params = BTreeMap::new();
        for (name, param) in &self.parameters {
            let (ty, value) = match param.default {
                ShaderDefault::Float(v) => (ShaderValueType::Float, Value::F32(v)),
                ShaderDefault::Vec2(v) => (ShaderValueType::Vec2, Value::Vec2(v.to_array())),
                ShaderDefault::Vec3(v) => (ShaderValueType::Vec3, Value::Vec3(v.to_array())),
                ShaderDefault::Vec4(v) => (ShaderValueType::Vec4, Value::Vec4(v.to_array())),
            };
            if value.validate(name).is_err()
                || param.slot as usize >= MAX_MATERIAL_PARAMETERS
                || types.insert(param.slot, ty).is_some()
            {
                return Err(invalid(
                    "non-finite default, duplicate or invalid parameter slot",
                ));
            }
            params.insert(format!("p{:02}", param.slot), (name, param.slot, value));
        }
        // Pack by numeric slot, retaining the semantic name as field ID in NM3S.
        let layout = if params.is_empty() {
            None
        } else {
            let packed = MaterialParameterLayout::packed(
                &params
                    .iter()
                    .map(|(k, (_, _, v))| (k.clone(), *v))
                    .collect(),
            )
            .map_err(|e| invalid(&e.to_string()))?;
            let fields = packed
                .fields()
                .iter()
                .map(|field| {
                    let (name, slot, _) = params[field.name()];
                    MaterialUniformField::new(
                        name,
                        format!("p{slot}"),
                        field.kind(),
                        field.offset(),
                    )
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| invalid(&e.to_string()))?;
            Some(
                MaterialParameterLayout::new(fields, packed.byte_size())
                    .map_err(|e| invalid(&e.to_string()))?,
            )
        };
        let mut textures = BTreeSet::new();
        for (name, t) in &self.textures {
            if name.trim().is_empty()
                || self.parameters.contains_key(name)
                || t.slot > 1
                || !textures.insert(t.slot)
            {
                return Err(invalid("invalid or duplicate texture name/slot"));
            }
        }
        Ok((types, layout, textures))
    }
    pub fn emit_wesl(&self) -> Result<LoweredShaderGraph, Error> {
        let invalid = |msg: &str| Error::Declaration(msg.into());
        if self.schema != 1
            || !self.vertex_bounds_padding.is_finite()
            || self.vertex_bounds_padding < 0.0
        {
            return Err(invalid(
                "expected schema 1 and finite non-negative bounds padding",
            ));
        }
        if self.nodes.len() > MAX_SHADER_NODES {
            return Err(Error::TooManyNodes);
        }
        if !self.subgraphs.is_empty() {
            return Err(invalid("expand subgraphs before emission"));
        }
        let (types, layout, textures) = self.declarations()?;
        let ir = ShaderGraphIr {
            nodes: self.nodes.clone(),
        };
        for (&id, op) in &ir.nodes {
            if let SampleTexture2d { slot, .. } = op
                && !textures.contains(slot)
            {
                return Err(Error::InvalidSlot(id));
            }
        }
        let plan = ir.typed_plan(Some(&types))?;
        if let Some(root) = plan.vertex
            && let Some(id) = ir
                .live(root)
                .into_iter()
                .find(|id| matches!(ir.nodes[id], UniformParam(_)))
        {
            return Err(Error::DisplacementHistoryUnsupported(id));
        }
        let (source, source_lines) = ir.emit_plan(plan, true)?;
        let tier = match self.tier {
            ShaderGraphTier::FullPbr => MaterialLayoutTier::FullPbr,
            ShaderGraphTier::LeanPbr => MaterialLayoutTier::LeanPbr,
            ShaderGraphTier::UnlitCustom => MaterialLayoutTier::UnlitCustom,
        };
        Ok(LoweredShaderGraph {
            source,
            source_lines,
            layout,
            options: Material3dOptions {
                tier,
                vertex_bounds_padding: self.vertex_bounds_padding,
                uses_scene_color: false,
            },
        })
    }
}
