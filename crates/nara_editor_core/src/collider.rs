//! Shape-dependent fields shared by inspection and command admission.
use crate::EditorCommand;
use nara_reflect::{
    ComponentCodecError, ComponentFieldPath, ComponentFieldPathSegment, ComponentTypeId,
    ComponentValue, Schema, SchemaValue,
};
use nara_scene::components::{Collider3dSource, ColliderGeometrySource, ColliderSource};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ColliderProduct {
    MeshBounds,
    MeshTrimesh,
    ConvexHullSet,
}

impl ColliderProduct {
    /// The stricter triangle requirement also satisfies bounds queries.
    pub fn intersection(self, other: Self) -> Option<Self> {
        match (self, other) {
            (a, b) if a == b => Some(a),
            (Self::MeshTrimesh, Self::MeshBounds) | (Self::MeshBounds, Self::MeshTrimesh) => {
                Some(Self::MeshTrimesh)
            }
            _ => None,
        }
    }

    pub fn common<'a>(
        values: impl IntoIterator<Item = Option<&'a ComponentValue>>,
    ) -> Option<Self> {
        values
            .into_iter()
            .map(|v| Self::for_value(v?))
            .reduce(|a, b| a?.intersection(b?))
            .flatten()
    }

    pub(crate) fn accepts(self, source: Self) -> bool {
        self.intersection(source) == Some(source)
    }

    pub fn for_value(value: &ComponentValue) -> Option<Self> {
        Self::for_shape(shape(value))
    }

    pub fn for_shape(shape: &str) -> Option<Self> {
        match shape {
            "mesh_bounds" => Some(Self::MeshBounds),
            "mesh_trimesh" => Some(Self::MeshTrimesh),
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
        ColliderSource::COMPONENT_ID
            | ColliderGeometrySource::COMPONENT_ID
            | Collider3dSource::COMPONENT_ID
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

/// The inspector switches shape before it can offer the corresponding mesh picker.
/// Keep field constraints and all other native validators in the preview projection.
pub(crate) fn draft_catalog(
    catalog: &nara_reflect::ComponentSchemaCatalog,
) -> Result<Option<nara_reflect::ComponentSchemaCatalog>, nara_reflect::ComponentRegistryError> {
    let Some(collider) = catalog.get(Collider3dSource::COMPONENT_ID) else {
        return Ok(None);
    };
    if !collider.has_value_validator() {
        return Ok(None);
    }
    let schemas = catalog.components().iter().cloned().map(|schema| {
        if schema.id() != collider.id() {
            return schema;
        }
        schema.with_value_validator(|_, value| {
            if ColliderProduct::for_value(value.as_value()).is_some()
                && matches!(
                    value.as_value().get("mesh"),
                    None | Some(ComponentValue::Null)
                )
            {
                return Ok(());
            }
            Collider3dSource::decode_component(value).map(|_| ())
        })
    });
    nara_reflect::ComponentSchemaCatalog::from_components(schemas).map(Some)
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
                && !kind
                    .zip(ColliderProduct::for_value(current))
                    .is_some_and(|(new, old)| new.accepts(old))
            {
                writes.push(("mesh", ComponentValue::Null));
            }
            if new == "cuboid"
                && current
                    .get("half_extents")
                    .map(|v| nara_core::Vec3::decode(v.into(), "half_extents"))
                    .transpose()?
                    .is_some_and(|v| v.min_element() <= 0.0)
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
            (Some(ColliderProduct::MeshBounds | ColliderProduct::MeshTrimesh), true) => {
                format!("requires a mesh asset for {shape}")
            }
            (Some(ColliderProduct::ConvexHullSet), true) => {
                format!("requires a convex hull set in mesh for {shape}")
            }
            (None, false) => format!("mesh is incompatible with {shape}"),
            _ => match shape {
                "cuboid" => "requires positive half extents for cuboid".into(),
                "heightfield" => {
                    "requires positive scale and a matching grid of heights (at least 2 × 2)".into()
                }
                "convex_hull" => {
                    "requires at least four non-coplanar vertices for convex_hull".into()
                }
                "trimesh" => {
                    "requires vertices and valid non-degenerate triangle indices for trimesh".into()
                }
                _ => format!("{shape} geometry is invalid ({error})"),
            },
        };
    }
    error.to_string()
}

pub(crate) fn discriminator(id: &ComponentTypeId, path: &ComponentFieldPath) -> bool {
    matches!(
        (id.as_str(), path.top_level_field()),
        (ColliderSource::COMPONENT_ID, Some("radius"))
            | (ColliderGeometrySource::COMPONENT_ID, Some("shape"))
            | (Collider3dSource::COMPONENT_ID, Some("shape"))
    )
}

pub(crate) fn mesh_slot(id: &ComponentTypeId, path: &ComponentFieldPath) -> bool {
    id.as_str() == Collider3dSource::COMPONENT_ID && path.top_level_field() == Some("mesh")
}

/// Include null mesh overrides masking a product inherited from another shape.
pub(crate) fn geometry(id: &ComponentTypeId, value: &ComponentValue) -> ComponentValue {
    let mut fields = value.as_map().cloned().unwrap_or_default();
    fields.retain(|key, _| {
        key == "mesh"
            || key == "radius" && id.as_str() == ColliderSource::COMPONENT_ID
            || applicable(id, value, &ComponentFieldPath::from_fields([key.as_str()]))
    });
    ComponentValue::Map(fields)
}

pub(crate) fn validate(
    id: &ComponentTypeId,
    value: &ComponentValue,
) -> Result<(), ComponentCodecError> {
    match id.as_str() {
        ColliderGeometrySource::COMPONENT_ID => {
            ColliderGeometrySource::decode_component(value.into())?
                .shape
                .validate()?;
        }
        ColliderSource::COMPONENT_ID => {
            let c = ColliderSource::decode_component(value.into())?;
            if let Some(r) = c.radius {
                if !r.is_finite() || r <= 0. {
                    return Err(ComponentCodecError::invalid_field(
                        "radius",
                        "a positive finite radius",
                    ));
                }
            } else if !c.half_extents.is_finite() || c.half_extents.min_element() <= 0. {
                return Err(ComponentCodecError::invalid_field(
                    "half_extents",
                    "positive finite box dimensions",
                ));
            }
        }
        Collider3dSource::COMPONENT_ID => {
            let c = Collider3dSource::decode_component(value.into())?;
            c.validate()?;
            let vertices = &c.vertices;
            if c.shape == "trimesh" {
                for tri in c.indices.0.as_chunks::<3>().0 {
                    let [a, b, d] = tri.map(|i| vertices[i as usize]);
                    let area = (b - a).cross(d - a).length_squared();
                    if !area.is_finite() || area <= 0. {
                        return Err(ComponentCodecError::invalid_field(
                            "indices",
                            "non-degenerate triangles",
                        ));
                    }
                }
            } else if c.shape == "convex_hull" {
                // Find a line, plane and a point outside it in linear time.
                let origin = vertices[0].as_dvec3();
                let offsets = || vertices.iter().map(|v| v.as_dvec3() - origin);
                let full = offsets()
                    .find(|v| v.length_squared() > 0.)
                    .and_then(|axis| {
                        offsets()
                            .map(|v| axis.cross(v))
                            .find(|v| v.length_squared() > 0.)
                    })
                    .is_some_and(|normal| {
                        offsets().any(|v| {
                            normal.dot(v).abs() > f64::EPSILON * 8. * normal.length() * v.length()
                        })
                    });
                if !full {
                    return Err(ComponentCodecError::invalid_field(
                        "vertices",
                        "non-coplanar convex hull vertices",
                    ));
                }
            }
        }
        _ => return nara_scene::components::validate_builtin_component(id.as_str(), value.into()),
    }
    Ok(())
}
