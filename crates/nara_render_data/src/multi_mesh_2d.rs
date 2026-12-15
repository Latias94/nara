use std::{
    ops::Range,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use nara_asset::{AssetSlot, image::ImageAsset};
use nara_core::{Color, Vec2, Vec4};
use nara_ecs::Component;
use nara_reflect::{
    ComponentCodecError, ComponentValue, ComponentValueRef, ComponentValueShape, Schema,
    SchemaValue,
};
use nara_scene::spatial::Transform2d;

use crate::{AlphaMode, TextureRef, TextureRegion};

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
    edit: Option<(u64, Range<usize>)>,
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
    #[error("2D mesh instance edit is out of range")]
    OutOfRange,
    #[error("2D mesh instance revisions are exhausted")]
    RevisionExhausted,
}

impl MultiMesh2dInstances {
    pub fn new(
        instances: impl Into<Arc<[MultiMesh2dInstance]>>,
    ) -> Result<Self, MultiMesh2dInstancesError> {
        let instances = instances.into();
        let bounds = Self::bounds(&instances, 0)?;
        Ok(Self {
            instances,
            revision: next_revision()?,
            bounds,
            edit: None,
        })
    }

    fn bounds(
        instances: &[MultiMesh2dInstance],
        first: usize,
    ) -> Result<Option<InstanceBounds>, MultiMesh2dInstancesError> {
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
                return Err(MultiMesh2dInstancesError::InvalidInstance(first + index));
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
        Ok(bounds)
    }

    /// Edits a contiguous range, preserving the count and every instance ordinal.
    pub fn set_range(
        &mut self,
        first: usize,
        instances: &[MultiMesh2dInstance],
    ) -> Result<(), MultiMesh2dInstancesError> {
        let end = first
            .checked_add(instances.len())
            .ok_or(MultiMesh2dInstancesError::OutOfRange)?;
        let range = first..end;
        let old = self
            .instances
            .get(range.clone())
            .ok_or(MultiMesh2dInstancesError::OutOfRange)?;
        if old != instances {
            let bounds = [
                Self::bounds(&self.instances[..first], 0)?,
                Self::bounds(instances, first)?,
                Self::bounds(&self.instances[end..], end)?,
            ]
            .into_iter()
            .flatten()
            .reduce(InstanceBounds::union);
            let revision = next_revision()?;
            Arc::make_mut(&mut self.instances)[range.clone()].copy_from_slice(instances);
            self.edit = Some((self.revision(), range));
            self.revision = revision;
            self.bounds = bounds;
        }
        Ok(())
    }

    /// Returns a contiguous upload range relative to the given resident revision.
    #[must_use]
    pub fn dirty_range_since(&self, revision: u64) -> Range<usize> {
        if self.revision() == revision {
            return 0..0;
        }
        match &self.edit {
            Some((prior, range)) if *prior == revision => range.clone(),
            _ => 0..self.instances.len(),
        }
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

impl InstanceBounds {
    fn union(self, other: Self) -> Self {
        Self {
            unit: Aabb2d {
                min: self.unit.min.min(other.unit.min),
                max: self.unit.max.max(other.unit.max),
            },
            centers: Aabb2d {
                min: self.centers.min.min(other.centers.min),
                max: self.centers.max.max(other.centers.max),
            },
            max_x_axis: self.max_x_axis.max(other.max_x_axis),
            max_y_axis: self.max_y_axis.max(other.max_y_axis),
        }
    }
}

fn next_revision() -> Result<Arc<u64>, MultiMesh2dInstancesError> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
        value.checked_add(1)
    })
    .map(Arc::new)
    .map_err(|_| MultiMesh2dInstancesError::RevisionExhausted)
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
    /// Limits drawing to a prefix, preserving the resident instance buffer.
    #[schema(default)]
    pub visible_count: Option<u32>,
    /// Base quad extent, scaled and rotated by each instance.
    #[schema(default = Vec2::splat(32.0))]
    pub size: Vec2,
    #[schema(default)]
    pub texture: Option<TextureRef>,
    #[schema(default)]
    pub normal_map: Option<AssetSlot<ImageAsset>>,
    #[schema(default = 1.0)]
    pub normal_scale: f32,
    #[schema(default)]
    pub layer: i32,
    /// Added to the entity's world Z for painter ordering.
    #[schema(default)]
    pub z_order: f32,
    #[schema(default = AlphaMode::Blend(nara_asset::BlendMode::Straight))]
    pub alpha_mode: AlphaMode,
    #[schema(default = true)]
    pub lit: bool,
}

impl Default for MultiMesh2d {
    fn default() -> Self {
        Self {
            instances: MultiMesh2dInstances::default(),
            visible_count: None,
            size: Vec2::splat(32.0),
            texture: None,
            normal_map: None,
            normal_scale: 1.0,
            layer: 0,
            z_order: 0.0,
            alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Straight),
            lit: true,
        }
    }
}

impl MultiMesh2d {
    render_setters!(
        with_size(size: Vec2),
        with_normal_scale(normal_scale: f32),
        with_layer(layer: i32),
        with_z_order(z_order: f32),
        with_alpha_mode(alpha_mode: AlphaMode),
        with_lit(lit: bool),
    );

    #[must_use]
    pub fn with_instances(mut self, instances: MultiMesh2dInstances) -> Self {
        self.instances = instances;
        self
    }

    #[must_use]
    pub fn with_texture(mut self, texture: impl Into<TextureRef>) -> Self {
        self.texture = Some(texture.into());
        self
    }

    #[must_use]
    pub fn with_normal_map(mut self, normal_map: impl Into<AssetSlot<ImageAsset>>) -> Self {
        self.normal_map = Some(normal_map.into());
        self
    }

    /// Finishes the builder with a render-layer component for spawning the entity.
    #[must_use]
    pub fn with_layers(
        self,
        layers: impl Into<crate::RenderLayers>,
    ) -> (Self, crate::RenderLayers) {
        (self, layers.into())
    }

    #[must_use]
    pub fn with_visible_count(mut self, count: impl Into<Option<u32>>) -> Self {
        self.visible_count = count.into();
        self
    }

    #[must_use]
    pub fn visible_instances(&self) -> &[MultiMesh2dInstance] {
        let all = self.instances.as_slice();
        let count = self
            .visible_count
            .map_or(all.len(), |count| (count as usize).min(all.len()));
        &all[..count]
    }

    /// Sets the full quad size in local scene units.
    #[must_use]
    pub const fn rect(mut self, size: Vec2) -> Self {
        self.size = size;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_reflect::ComponentValue;

    #[test]
    fn omitted_alpha_mode_round_trips_as_straight_blend() {
        let ComponentValue::Map(mut fields) = MultiMesh2d::default().encode_component().unwrap()
        else {
            panic!("multi-mesh schema must encode a record");
        };
        fields.remove("alpha_mode");
        let mesh = MultiMesh2d::decode_component((&ComponentValue::Map(fields)).into()).unwrap();
        assert_eq!(
            mesh.alpha_mode,
            AlphaMode::Blend(nara_asset::BlendMode::Straight)
        );
        assert_eq!(
            MultiMesh2d::decode_postcard(&mesh.encode_postcard().unwrap()).unwrap(),
            mesh
        );
    }
}
