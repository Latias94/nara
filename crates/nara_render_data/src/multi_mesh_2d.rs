use std::sync::{
    Arc, Weak,
    atomic::{AtomicU64, Ordering},
};

use nara_asset::{AssetProductRef, Handle, image::ImageAsset};
use nara_core::{Color, Vec2, Vec4};
use nara_ecs::Component;
use nara_reflect::{
    ComponentCodecError, ComponentValue, ComponentValueRef, ComponentValueShape, Schema,
    SchemaValue,
};
use nara_scene::spatial::Transform2d;

use crate::{AlphaMode2d, TextureRegion};

/// One quad in a [`MultiMesh2d`], in the owning entity's local space.
#[derive(Debug, Clone, Copy, PartialEq, SchemaValue)]
pub struct MultiMesh2dInstance {
    #[schema(default)]
    pub translation: Vec2,
    /// Counterclockwise angle in radians.
    #[schema(default)]
    pub rotation: f32,
    #[schema(default = Vec2::ONE)]
    pub scale: Vec2,
    #[schema(default = Color::WHITE)]
    pub color: Color,
    #[schema(default = TextureRegion::FULL)]
    pub uv_rect: TextureRegion,
    #[schema(default)]
    pub custom_data: Vec4,
}

impl Default for MultiMesh2dInstance {
    fn default() -> Self {
        Self {
            translation: Vec2::ZERO,
            rotation: 0.0,
            scale: Vec2::ONE,
            color: Color::WHITE,
            uv_rect: TextureRegion::FULL,
            custom_data: Vec4::ZERO,
        }
    }
}

/// An axis-aligned 2D bounding box with inclusive extrema.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Aabb2d {
    pub min: Vec2,
    pub max: Vec2,
}

/// Immutable instance storage. Cloning shares the slice, revision and bounds.
#[derive(Debug, Clone, Default)]
pub struct MultiMesh2dInstances {
    instances: Arc<[MultiMesh2dInstance]>,
    revision: Arc<u64>,
    bounds: Option<InstanceBounds>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct InstanceBounds {
    unit: Aabb2d,
    centers: Aabb2d,
    max_x_axis: Vec2,
    max_y_axis: Vec2,
}

impl PartialEq for MultiMesh2dInstances {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.instances, &other.instances) || self.instances == other.instances
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MultiMesh2dInstancesError {
    #[error("2D mesh instance {0} has a non-finite value or an invalid UV region")]
    InvalidInstance(usize),
    #[error("2D mesh instance revisions are exhausted")]
    RevisionExhausted,
}

impl MultiMesh2dInstances {
    pub fn new(
        instances: impl Into<Arc<[MultiMesh2dInstance]>>,
    ) -> Result<Self, MultiMesh2dInstancesError> {
        static NEXT_REVISION: AtomicU64 = AtomicU64::new(1);
        let instances = instances.into();
        let mut bounds: Option<InstanceBounds> = None;
        for (index, instance) in instances.iter().enumerate() {
            let center = instance.translation;
            let (sin, cos) = instance.rotation.sin_cos();
            let x = (Vec2::new(cos, sin) * instance.scale.x).abs();
            let y = (Vec2::new(-sin, cos) * instance.scale.y).abs();
            let half = x * 0.5 + y * 0.5;
            let (min, max) = (center - half, center + half);
            let color = instance.color;
            if !min.is_finite()
                || !max.is_finite()
                || !instance.custom_data.is_finite()
                || !Vec4::new(color.r, color.g, color.b, color.a).is_finite()
                || !instance.uv_rect.is_valid_uv()
            {
                return Err(MultiMesh2dInstancesError::InvalidInstance(index));
            }
            if let Some(bounds) = &mut bounds {
                bounds.unit.min = bounds.unit.min.min(min);
                bounds.unit.max = bounds.unit.max.max(max);
                bounds.centers.min = bounds.centers.min.min(center);
                bounds.centers.max = bounds.centers.max.max(center);
                bounds.max_x_axis = bounds.max_x_axis.max(x);
                bounds.max_y_axis = bounds.max_y_axis.max(y);
            } else {
                bounds = Some(InstanceBounds {
                    unit: Aabb2d { min, max },
                    centers: Aabb2d {
                        min: center,
                        max: center,
                    },
                    max_x_axis: x,
                    max_y_axis: y,
                });
            }
        }
        let revision = NEXT_REVISION
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1)
            })
            .map_err(|_| MultiMesh2dInstancesError::RevisionExhausted)?;
        Ok(Self {
            instances,
            revision: Arc::new(revision),
            bounds,
        })
    }

    #[must_use]
    pub fn as_slice(&self) -> &[MultiMesh2dInstance] {
        &self.instances
    }

    /// Tracks the lifetime of this revision across all clones of the instance buffer.
    #[must_use]
    pub fn weak_revision(&self) -> Weak<u64> {
        Arc::downgrade(&self.revision)
    }

    #[must_use]
    pub fn revision(&self) -> u64 {
        *self.revision
    }

    /// Conservative local bounds for a base quad of the given size, in constant time.
    #[must_use]
    pub fn local_bounds(&self, size: Vec2) -> Option<Aabb2d> {
        let bounds = self.bounds?;
        let half = size.abs() * 0.5;
        let extent = bounds.max_x_axis * half.x + bounds.max_y_axis * half.y;
        let grow = (half - Vec2::splat(0.5)).max(Vec2::ZERO);
        let padding = bounds.max_x_axis * grow.x + bounds.max_y_axis * grow.y;
        Some(Aabb2d {
            min: (bounds.centers.min - extent).max(bounds.unit.min - padding),
            max: (bounds.centers.max + extent).min(bounds.unit.max + padding),
        })
    }
}

impl SchemaValue for MultiMesh2dInstances {
    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Vec::<MultiMesh2dInstance>::value_shape()
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        self.instances
            .iter()
            .map(SchemaValue::encode)
            .collect::<Result<_, _>>()
            .map(ComponentValue::List)
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        Self::new(Vec::<MultiMesh2dInstance>::decode(value, field)?)
            .map_err(|_| ComponentCodecError::invalid_field(field, "valid 2D mesh instances"))
    }
}

nara_reflect::__schema_postcard_methods! {
    impl nara_reflect::PostcardField for MultiMesh2dInstances {
        fn write<S: nara_reflect::__macro_support::postcard_serde::Serializer>(&self, serializer: S, depth: usize, budget: &mut nara_reflect::PostcardElementBudget) -> Result<S::Ok, S::Error> {
            nara_reflect::PostcardField::write(&self.instances.to_vec(), serializer, depth, budget)
        }
        fn read<'de, D: nara_reflect::__macro_support::postcard_serde::Deserializer<'de>>(deserializer: D, depth: usize, budget: &mut nara_reflect::PostcardElementBudget) -> Result<Self, D::Error> {
            let instances = <Vec<MultiMesh2dInstance> as nara_reflect::PostcardField>::read(deserializer, depth, budget)?;
            Self::new(instances).map_err(nara_reflect::__macro_support::postcard_serde::de::Error::custom)
        }
    }
}

/// A single painter-ordered draw of many quads sharing a texture and lighting state.
#[derive(Debug, Clone, PartialEq, Component, Schema)]
#[require(Transform2d)]
#[schema(
    id = "nara.MultiMesh2d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
pub struct MultiMesh2d {
    #[schema(default)]
    pub instances: MultiMesh2dInstances,
    /// Base quad extent, scaled and rotated by each instance.
    #[schema(default = Vec2::splat(32.0))]
    pub size: Vec2,
    #[schema(skip)]
    pub texture: Option<Handle<ImageAsset>>,
    #[schema(skip)]
    pub normal_map: Option<Handle<ImageAsset>>,
    /// Durable scene reference used when there is no explicit texture handle.
    #[schema(default)]
    pub texture_source: Option<AssetProductRef>,
    /// Durable scene reference used when there is no explicit normal map handle.
    #[schema(default)]
    pub normal_map_source: Option<AssetProductRef>,
    #[schema(default = 1.0)]
    pub normal_scale: f32,
    #[schema(default)]
    pub layer: i32,
    /// Added to the entity's world Z for painter ordering.
    #[schema(default)]
    pub z_order: f32,
    #[schema(default)]
    pub alpha_mode: AlphaMode2d,
    #[schema(default = true)]
    pub lit: bool,
}

impl Default for MultiMesh2d {
    fn default() -> Self {
        Self {
            instances: MultiMesh2dInstances::default(),
            size: Vec2::splat(32.0),
            texture: None,
            normal_map: None,
            texture_source: None,
            normal_map_source: None,
            normal_scale: 1.0,
            layer: 0,
            z_order: 0.0,
            alpha_mode: AlphaMode2d::default(),
            lit: true,
        }
    }
}
