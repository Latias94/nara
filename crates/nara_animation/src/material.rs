use nara_core::{Color, Vec2, Vec3, Vec4};
use nara_reflect::ComponentFieldPath;

use crate::KeyframeValue;

#[cfg(feature = "runtime")]
mod runtime;
#[cfg(feature = "runtime")]
pub use runtime::{MaterialAnimationScope, MaterialAnimationSource};
#[cfg(feature = "runtime")]
pub(crate) use runtime::{discard_clip, discard_graph};

/// Shared by the 2D and 3D material property writers.
pub const MATERIAL_ANIMATION_COMPONENT_ID: &str = "nara.MaterialParameterOverrides";

pub(crate) fn canonical_alias(
    component: &str,
    path: &ComponentFieldPath,
) -> Option<ComponentFieldPath> {
    use nara_reflect::ComponentFieldPathSegment::Field;
    if component == MATERIAL_ANIMATION_COMPONENT_ID {
        match path.segments() {
            [Field(name)] if name == "tint" => return Some(material_base_color_path()),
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
                return Some(material_parameter_path(id));
            }
            _ => {}
        }
    }
    None
}

#[cfg(feature = "runtime")]
pub(crate) fn field_key(path: &ComponentFieldPath) -> String {
    use nara_reflect::ComponentFieldPathSegment::Field;
    match path.segments() {
        [Field(group), Field(name)] if group == "shader" => format!("shader.{name}"),
        _ => path.to_string(),
    }
}

/// The full semantic ID is a single segment, even if it contains dots.
#[must_use]
pub fn material_parameter_path(name: impl Into<String>) -> ComponentFieldPath {
    ComponentFieldPath::from_fields(["shader".to_owned(), name.into()])
}

#[must_use]
pub fn material_base_color_path() -> ComponentFieldPath {
    ComponentFieldPath::from_fields(["base_color"])
}

#[must_use]
pub fn material_emissive_path() -> ComponentFieldPath {
    ComponentFieldPath::from_fields(["emissive"])
}

#[must_use]
pub fn material_metallic_path() -> ComponentFieldPath {
    ComponentFieldPath::from_fields(["metallic"])
}

#[must_use]
pub fn material_roughness_path() -> ComponentFieldPath {
    ComponentFieldPath::from_fields(["roughness"])
}

impl From<f32> for KeyframeValue {
    fn from(value: f32) -> Self {
        Self::F32(value)
    }
}

impl From<Vec2> for KeyframeValue {
    fn from(value: Vec2) -> Self {
        Self::Vec2(value)
    }
}

impl From<Vec3> for KeyframeValue {
    fn from(value: Vec3) -> Self {
        Self::Vec3(value)
    }
}

impl From<Vec4> for KeyframeValue {
    fn from(value: Vec4) -> Self {
        Self::Vec4(value)
    }
}

impl From<Color> for KeyframeValue {
    fn from(value: Color) -> Self {
        Self::Color(value)
    }
}

impl From<i64> for KeyframeValue {
    fn from(value: i64) -> Self {
        Self::I64(value)
    }
}
