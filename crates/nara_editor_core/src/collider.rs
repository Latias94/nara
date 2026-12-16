//! Shape-dependent fields shared by inspection and command admission.
use crate::EditorCommand;
use nara_reflect::{
    ComponentCodecError, ComponentFieldPath, ComponentFieldPathSegment, ComponentTypeId,
    ComponentValue, Schema, SchemaValue,
};
use nara_scene::components::{Collider3dSource, ColliderSource};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ColliderProduct {
    Mesh,
    ConvexHullSet,
}

impl ColliderProduct {
    pub fn for_shape(shape: &str) -> Option<Self> {
        match shape {
            "mesh_bounds" | "mesh_trimesh" => Some(Self::Mesh),
            "convex_hull_set" => Some(Self::ConvexHullSet),
            _ => None,
        }
    }
}

fn shape(value: &ComponentValue) -> &str {
    value
        .get("shape")
        .and_then(ComponentValue::as_str)
        .unwrap_or("cuboid")
}

pub(crate) fn is_collider(id: &ComponentTypeId) -> bool {
    matches!(
        id.as_str(),
        ColliderSource::COMPONENT_ID | Collider3dSource::COMPONENT_ID
    )
}

pub(crate) fn applicable(
    id: &ComponentTypeId,
    value: &ComponentValue,
    path: &ComponentFieldPath,
) -> bool {
    let Some(ComponentFieldPathSegment::Field(field)) = path.segments().first() else {
        return true;
    };
    match id.as_str() {
        Collider3dSource::COMPONENT_ID => {
            let shape = shape(value);
            match field.as_str() {
                "half_extents" => shape == "cuboid",
                "radius" => matches!(shape, "sphere" | "capsule_y" | "cylinder_y"),
                "half_height" => matches!(shape, "capsule_y" | "cylinder_y"),
                "vertices" => matches!(shape, "convex_hull" | "trimesh"),
                "indices" => shape == "trimesh",
                "heightfield_scale" | "heightfield_rows" | "heightfield_columns" | "heights" => {
                    shape == "heightfield"
                }
                "mesh" => ColliderProduct::for_shape(shape).is_some(),
                _ => true,
            }
        }
        ColliderSource::COMPONENT_ID => {
            let circle = Collider2dShape::of(value) == Collider2dShape::Circle;
            match field.as_str() {
                "half_extents" => !circle,
                "radius" => circle,
                _ => true,
            }
        }
        _ => true,
    }
}

/// Companion writes belong to the same staged command, including prefab overrides.
pub(crate) fn companions(
    current: &ComponentValue,
    id: &ComponentTypeId,
    path: &ComponentFieldPath,
    next: &ComponentValue,
) -> Result<Vec<(&'static str, ComponentValue)>, ComponentCodecError> {
    // Writing the optional radius itself is also the 2D shape switch.
    let discriminator = id.as_str() == ColliderSource::COMPONENT_ID
        && matches!(path.segments(), [ComponentFieldPathSegment::Field(field)] if field == "radius");
    if !discriminator && !applicable(id, current, path) {
        return Err(ComponentCodecError::invalid_field(
            path.to_string(),
            "geometry compatible with the current collider shape",
        ));
    }
    let mut writes = Vec::new();
    let [ComponentFieldPathSegment::Field(field)] = path.segments() else {
        return Ok(writes);
    };
    match (id.as_str(), field.as_str()) {
        (Collider3dSource::COMPONENT_ID, "shape") => {
            let new = next.as_str().unwrap_or_default();
            let kind = ColliderProduct::for_shape(new);
            if !matches!(current.get("mesh"), None | Some(ComponentValue::Null))
                && (kind.is_none() || kind != ColliderProduct::for_shape(shape(current)))
            {
                writes.push(("mesh", ComponentValue::Null));
            }
            if new == "cuboid"
                && Collider3dSource::decode_component(current.into())?
                    .half_extents
                    .min_element()
                    <= 0.0
            {
                writes.push((
                    "half_extents",
                    Collider3dSource::default().half_extents.encode()?,
                ));
            }
        }
        (ColliderSource::COMPONENT_ID, "radius")
            if *next == ComponentValue::Null
                && ColliderSource::decode_component(current.into())?
                    .half_extents
                    .min_element()
                    <= 0.0 =>
        {
            writes.push((
                "half_extents",
                ColliderSource::default().half_extents.encode()?,
            ));
        }
        _ => {}
    }
    Ok(writes)
}

/// The 2D source stores its discriminator in the optional radius itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Collider2dShape {
    Box,
    Circle,
}

impl Collider2dShape {
    pub fn of(value: &ComponentValue) -> Self {
        match value.get("radius") {
            None | Some(ComponentValue::Null) => Self::Box,
            _ => Self::Circle,
        }
    }

    pub fn switch(self, entities: Vec<nara_core::EntityUuid>) -> EditorCommand {
        EditorCommand::SetField {
            entities,
            component: ComponentTypeId::new(ColliderSource::COMPONENT_ID),
            path: ComponentFieldPath::from_fields(["radius"]),
            value: match self {
                Self::Box => ComponentValue::Null,
                Self::Circle => ComponentValue::f64(0.5).expect("finite radius"),
            },
        }
    }
}

pub(crate) fn describe_error(
    id: &ComponentTypeId,
    value: &ComponentValue,
    error: ComponentCodecError,
) -> String {
    if id.as_str() == Collider3dSource::COMPONENT_ID {
        let shape = shape(value);
        let missing = matches!(value.get("mesh"), None | Some(ComponentValue::Null));
        return match (ColliderProduct::for_shape(shape), missing) {
            (Some(ColliderProduct::Mesh), true) => format!("requires a mesh asset for {shape}"),
            (Some(ColliderProduct::ConvexHullSet), true) => {
                format!("requires a convex hull set in mesh for {shape}")
            }
            (None, false) => format!("mesh is incompatible with {shape}"),
            _ => match shape {
                "cuboid" => "requires positive half extents for cuboid".into(),
                "heightfield" => {
                    "requires positive scale and a matching grid of heights (at least 2 × 2)".into()
                }
                "convex_hull" => "requires at least four vertices for convex_hull".into(),
                "trimesh" => "requires vertices and valid triangle indices for trimesh".into(),
                _ => format!("{shape} geometry is invalid ({error})"),
            },
        };
    }
    error.to_string()
}
