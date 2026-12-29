//! Per-entity semantic material properties. All color channels are linear.
use std::collections::BTreeMap;

use nara_asset::model::Material3dDescriptor;
use nara_core::{Color, Vec2, Vec3, Vec4};
use nara_ecs::Component;
use nara_reflect::{ComponentFieldPath, ComponentFieldPathSegment, Schema, SchemaValue};

#[cfg(feature = "material-animation")]
mod runtime;
#[cfg(feature = "material-animation")]
pub use runtime::{MaterialBinding, register_material_animation};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MaterialAnimationTarget {
    BaseColor,
    /// Linear RGB, with no transfer function. Color and Vec4 alpha are ignored.
    Emissive,
    Metallic,
    Roughness,
    ClearcoatFactor,
    /// Stable semantic ID, independent of the shader's member name and offset.
    ShaderParameter(String),
}

impl MaterialAnimationTarget {
    pub fn from_path(path: &ComponentFieldPath) -> Option<Self> {
        use ComponentFieldPathSegment::Field;
        match path.segments() {
            [Field(name)] => match name.as_str() {
                "base_color" | "tint" => Some(Self::BaseColor),
                "emissive" => Some(Self::Emissive),
                "metallic" => Some(Self::Metallic),
                "roughness" => Some(Self::Roughness),
                "clearcoat_factor" => Some(Self::ClearcoatFactor),
                _ => None,
            },
            [Field(group), Field(id)] if group == "shader" && valid_id(id) => {
                Some(Self::ShaderParameter(id.clone()))
            }
            // Text timelines parse dots into separate fields. Reassemble the semantic ID.
            [Field(group), parts @ ..] if group == "shader" && parts.len() > 1 => {
                let mut id = String::new();
                for part in parts {
                    let Field(name) = part else { return None };
                    if name.is_empty() {
                        return None;
                    }
                    if !id.is_empty() {
                        id.push('.');
                    }
                    id.push_str(name);
                }
                valid_id(&id).then_some(Self::ShaderParameter(id))
            }
            _ => None,
        }
    }

    fn key(&self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::BaseColor => "base_color".into(),
            Self::Emissive => "emissive".into(),
            Self::Metallic => "metallic".into(),
            Self::Roughness => "roughness".into(),
            Self::ClearcoatFactor => "clearcoat_factor".into(),
            Self::ShaderParameter(id) => format!("shader.{id}").into(),
        }
    }

    pub fn field_path(&self) -> ComponentFieldPath {
        match self {
            Self::ShaderParameter(id) => ComponentFieldPath::from_fields(["shader", id]),
            _ => ComponentFieldPath::from_fields([self.key()]),
        }
    }

    fn checked(&self, value: MaterialParameterValue) -> Option<MaterialParameterValue> {
        use MaterialParameterValue as Value;
        if !value.is_finite() {
            return None;
        }
        match (self, value) {
            (Self::BaseColor, Value::Color(_)) => Some(value),
            (Self::Emissive, Value::Color(c)) => Some(Value::Vec3(Vec3::new(c.r, c.g, c.b))),
            (Self::Emissive, Value::Vec4(v)) => Some(Value::Vec3(v.truncate())),
            (Self::Emissive, Value::Vec3(_)) => Some(value),
            (Self::Metallic | Self::Roughness | Self::ClearcoatFactor, Value::F32(v)) => {
                Some(Value::F32(v.clamp(0.0, 1.0)))
            }
            (Self::ShaderParameter(id), Value::Color(c)) if valid_id(id) => {
                Some(Value::Vec4(Vec4::new(c.r, c.g, c.b, c.a)))
            }
            (Self::ShaderParameter(id), _) if valid_id(id) => Some(value),
            _ => None,
        }
    }
}

impl From<MaterialAnimationTarget> for ComponentFieldPath {
    fn from(target: MaterialAnimationTarget) -> Self {
        target.field_path()
    }
}

// Matches the persistent semantic IDs used by material declarations.
fn valid_id(id: &str) -> bool {
    id.len() <= 128
        && !id.split('.').any(str::is_empty)
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
}

/// Schema representation of the animatable scalar, vector and linear color channels.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
#[cfg_attr(
    any(feature = "serde", feature = "authoring"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum MaterialParameterValue {
    #[schema(discriminant = 0)]
    F32(f32),
    #[schema(discriminant = 1)]
    I32(i32),
    #[schema(discriminant = 2)]
    U32(u32),
    #[schema(discriminant = 3)]
    Vec2(Vec2),
    #[schema(discriminant = 4)]
    Vec3(Vec3),
    #[schema(discriminant = 5)]
    Vec4(Vec4),
    #[schema(discriminant = 6)]
    Color(Color),
}

impl MaterialParameterValue {
    // GPU comparisons preserve the sign of zero. FixedBytes separately normalizes it.
    fn bits(self) -> [u32; 4] {
        match self {
            Self::F32(v) => [v.to_bits(), 0, 0, 0],
            Self::I32(v) => [v as u32, 0, 0, 0],
            Self::U32(v) => [v, 0, 0, 0],
            Self::Vec2(v) => [v.x, v.y, 0.0, 0.0].map(f32::to_bits),
            Self::Vec3(v) => v.extend(0.0).to_array().map(f32::to_bits),
            Self::Vec4(v) => v.to_array().map(f32::to_bits),
            Self::Color(c) => [c.r, c.g, c.b, c.a].map(f32::to_bits),
        }
    }

    fn same_bits(self, other: Self) -> bool {
        std::mem::discriminant(&self) == std::mem::discriminant(&other)
            && self.bits() == other.bits()
    }

    pub fn is_finite(self) -> bool {
        match self {
            Self::F32(v) => v.is_finite(),
            Self::I32(_) | Self::U32(_) => true,
            Self::Vec2(v) => v.is_finite(),
            Self::Vec3(v) => v.is_finite(),
            Self::Vec4(v) => v.is_finite(),
            Self::Color(c) => [c.r, c.g, c.b, c.a].into_iter().all(f32::is_finite),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid material parameter or value for {0:?}")]
pub struct InvalidMaterialParameter(pub MaterialAnimationTarget);

#[cfg(feature = "material-animation")]
use runtime::ActiveFields;
#[cfg(not(feature = "material-animation"))]
type ActiveFields = ();

/// Overrides apply only to this entity. Removing a field resumes following its binding.
#[derive(Component, Schema, Clone, Default, Debug, PartialEq)]
#[schema(
    id = "nara.MaterialParameterOverrides",
    version = 1,
    group = "Rendering",
    validate = Self::validate_schema,
    default,
    authoring_initial
)]
#[cfg_attr(
    any(feature = "serde", feature = "authoring"),
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct MaterialParameterOverrides {
    values: BTreeMap<String, MaterialParameterValue>,
    #[schema(skip)]
    #[cfg_attr(any(feature = "serde", feature = "authoring"), serde(skip))]
    animation: ActiveFields,
}

impl MaterialParameterOverrides {
    fn validate_schema(&self) -> Result<(), nara_reflect::ComponentCodecError> {
        for (name, value) in &self.values {
            let path = match name.strip_prefix("shader.") {
                Some(id) => ComponentFieldPath::from_fields(["shader", id]),
                None => ComponentFieldPath::from_fields([name]),
            };
            if !MaterialAnimationTarget::from_path(&path).is_some_and(|target| {
                target.key() == name.as_str() && target.checked(*value) == Some(*value)
            }) {
                return Err(nara_reflect::ComponentCodecError::invalid_field(
                    "values",
                    "canonical material targets with finite, correctly typed values",
                ));
            }
        }
        Ok(())
    }

    pub fn set(
        &mut self,
        target: MaterialAnimationTarget,
        value: MaterialParameterValue,
    ) -> Result<(), InvalidMaterialParameter> {
        let value = target
            .checked(value)
            .ok_or_else(|| InvalidMaterialParameter(target.clone()))?;
        let key = target.key().into_owned();
        #[cfg(feature = "material-animation")]
        self.animation.fields.remove(&key);
        self.values.insert(key, value);
        Ok(())
    }

    pub fn get(&self, target: &MaterialAnimationTarget) -> Option<MaterialParameterValue> {
        target.checked(*self.values.get(target.key().as_ref())?)
    }

    pub fn remove(&mut self, target: &MaterialAnimationTarget) -> Option<MaterialParameterValue> {
        let key = target.key();
        #[cfg(feature = "material-animation")]
        self.animation.fields.remove(key.as_ref());
        self.values.remove(key.as_ref())
    }

    pub fn clear(&mut self) {
        #[cfg(feature = "material-animation")]
        self.animation.fields.clear();
        self.values.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn base_color(&self) -> Option<Color> {
        match self.get(&MaterialAnimationTarget::BaseColor)? {
            MaterialParameterValue::Color(c) => Some(c),
            _ => None,
        }
    }

    /// Retain even currently unmatched IDs for a renderer using its last validated layout.
    pub fn shader_overrides(&self) -> ShaderOverrides {
        ShaderOverrides(
            self.values
                .iter()
                .filter_map(|(key, value)| Some((key.strip_prefix("shader.")?.to_owned(), *value)))
                .collect(),
        )
    }

    pub fn surface(&self) -> SurfaceOverrides {
        use MaterialAnimationTarget as Target;
        use MaterialParameterValue as Value;
        let scalar = |target| match self.get(&target) {
            Some(Value::F32(v)) => Some(v.to_bits()),
            _ => None,
        };
        SurfaceOverrides {
            base_color: self
                .base_color()
                .map(|c| [c.r, c.g, c.b, c.a].map(|v| v.clamp(0.0, 1.0).to_bits())),
            emissive: match self.get(&Target::Emissive) {
                Some(Value::Vec3(v)) => Some(v.to_array().map(|v| v.max(0.0).to_bits())),
                _ => None,
            },
            metallic: scalar(Target::Metallic),
            roughness: scalar(Target::Roughness),
            clearcoat_factor: scalar(Target::ClearcoatFactor),
        }
    }
}

/// Exact stock factors for a material cache key, independent of asset identity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SurfaceOverrides {
    base_color: Option<[u32; 4]>,
    emissive: Option<[u32; 3]>,
    metallic: Option<u32>,
    roughness: Option<u32>,
    clearcoat_factor: Option<u32>,
}

impl SurfaceOverrides {
    pub fn apply(self, base: &Material3dDescriptor) -> std::borrow::Cow<'_, Material3dDescriptor> {
        if self == Self::default() {
            return std::borrow::Cow::Borrowed(base);
        }
        let mut result = base.clone();
        if let Some(color) = self.base_color {
            let [r, g, b, a] = color.map(f32::from_bits);
            result.base_color = Color::rgba(r, g, b, a);
        }
        if let Some(rgb) = self.emissive {
            result.emissive = Vec3::from_array(rgb.map(f32::from_bits)).into();
        }
        if let Some(v) = self.metallic {
            result.metallic = f32::from_bits(v);
        }
        if let Some(v) = self.roughness {
            result.roughness = f32::from_bits(v);
        }
        if let Some(v) = self.clearcoat_factor {
            result.clearcoat_factor = f32::from_bits(v);
        }
        std::borrow::Cow::Owned(result)
    }
}

/// Immutable snapshot for draw keys and fallback binding. Excludes playback metadata.
#[derive(Clone, Debug, Default)]
pub struct ShaderOverrides(std::sync::Arc<[(String, MaterialParameterValue)]>);

impl PartialEq for ShaderOverrides {
    fn eq(&self, other: &Self) -> bool {
        self.0.len() == other.0.len()
            && self
                .0
                .iter()
                .zip(other.0.iter())
                .all(|((left, a), (right, b))| left == right && a.same_bits(*b))
    }
}

impl Eq for ShaderOverrides {}

impl std::hash::Hash for ShaderOverrides {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        for (id, value) in self.0.iter() {
            id.hash(state);
            std::mem::discriminant(value).hash(state);
            value.bits().hash(state);
        }
    }
}

impl ShaderOverrides {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns a copy only when a shader field matches the current layout and changes.
    pub fn shader_values<T: Clone>(
        &self,
        current: &BTreeMap<String, T>,
        semantic: impl Fn(&T) -> MaterialParameterValue,
        convert: impl Fn(MaterialParameterValue, &T) -> Option<T>,
    ) -> Option<BTreeMap<String, T>> {
        let mut next = None;
        for (id, value) in self.0.iter() {
            if let Some(old) = current.get(id)
                && value.is_finite()
                && let Some(new) = convert(*value, old)
                && !value.same_bits(semantic(old))
            {
                next.get_or_insert_with(|| current.clone())
                    .insert(id.clone(), new);
            }
        }
        next
    }
}
