use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use nara_asset::{
    AssetSlot,
    model::{Material3dAsset, MeshAsset},
};
use nara_core::{Aabb3d, Affine3A, RenderLayerMask, Vec4};
use nara_ecs::Component;
use nara_reflect::{
    ComponentCodecError, ComponentValue, ComponentValueRef, ComponentValueShape, Schema,
    SchemaValue,
};
use nara_scene::spatial::Transform3d;

use crate::dirty_revision::{DirtyRevisionHistory, apply_edits, plan_edits};

/// One dense instance in the local space of a [`MultiMesh3d`] entity.
#[derive(Clone, Copy, Debug, SchemaValue)]
pub struct MultiMesh3dInstance {
    #[schema(default = Affine3A::IDENTITY)]
    pub transform: Affine3A,
    #[schema(default = Vec4::ONE)]
    pub color: Vec4,
    /// Four finite floats passed to custom material hooks and compared by their bit patterns.
    #[schema(default)]
    pub custom: Vec4,
    /// Optional conservative mesh-local bounds, after morphing and skinning and before placement.
    /// Replaces the shared mesh bounds for rigid meshes and extends computed deformed bounds.
    #[schema(default)]
    pub bounds: Option<Aabb3d>,
}

impl PartialEq for MultiMesh3dInstance {
    fn eq(&self, other: &Self) -> bool {
        self.transform == other.transform
            && self.color == other.color
            && self.bounds == other.bounds
            && self.custom.to_array().map(f32::to_bits) == other.custom.to_array().map(f32::to_bits)
    }
}

impl Default for MultiMesh3dInstance {
    fn default() -> Self {
        Self {
            transform: Affine3A::IDENTITY,
            color: Vec4::ONE,
            custom: Vec4::ZERO,
            bounds: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MultiMesh3dInstancesError {
    #[error("3D mesh instance {0} has an invalid transform, color, or custom data")]
    InvalidInstance(usize),
    #[error("3D mesh instance edit is out of range")]
    OutOfRange,
    #[error("3D mesh instance revisions are exhausted")]
    RevisionExhausted,
}

/// Cloneable, validated instance storage. Clones share the records and edit history.
#[derive(Clone, Debug, Default)]
pub struct MultiMesh3dInstances {
    records: Arc<[MultiMesh3dInstance]>,
    revision: u64,
    history: DirtyRevisionHistory,
}

impl PartialEq for MultiMesh3dInstances {
    fn eq(&self, other: &Self) -> bool {
        self.revision == other.revision || self.records == other.records
    }
}

impl MultiMesh3dInstances {
    pub fn new(
        records: impl Into<Arc<[MultiMesh3dInstance]>>,
    ) -> Result<Self, MultiMesh3dInstancesError> {
        let records = records.into();
        for (index, record) in records.iter().enumerate() {
            validate(index, None, record)?;
        }
        Ok(Self {
            records,
            revision: next_revision()?,
            history: DirtyRevisionHistory::default(),
        })
    }

    #[must_use]
    pub fn as_slice(&self) -> &[MultiMesh3dInstance] {
        &self.records
    }

    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Replaces a range in place without changing the instance identities or count.
    pub fn set_range(
        &mut self,
        first: usize,
        records: &[MultiMesh3dInstance],
    ) -> Result<(), MultiMesh3dInstancesError> {
        self.set_ranges(&[(first, records)])
    }

    /// Atomically replaces ranges in input order. Later entries win overlaps.
    /// Every entry must be valid. Only a net change publishes a new revision.
    pub fn set_ranges(
        &mut self,
        edits: &[(usize, &[MultiMesh3dInstance])],
    ) -> Result<(), MultiMesh3dInstancesError> {
        let spans = plan_edits(
            &self.records,
            edits,
            MultiMesh3dInstancesError::OutOfRange,
            |index, old, record| validate(index, Some(old), record),
            |_, _, _| {},
        )?;
        if spans.is_empty() {
            return Ok(());
        }
        let revision = next_revision()?;
        apply_edits(&mut self.records, edits, &spans);
        self.history.record(self.revision, spans);
        self.revision = revision;
        Ok(())
    }

    /// The smallest range covering [`Self::dirty_spans_since`], or `0..0` if unchanged.
    #[must_use]
    pub fn dirty_range_since(&self, revision: u64) -> Range<usize> {
        self.history
            .range(revision, self.revision, self.records.len())
    }

    /// Sorted disjoint changes across the last 32 edits, including hidden instances.
    /// An edit with more than 64 disjoint spans is retained as one enclosing range.
    /// Unknown or expired revisions require the entire current slice.
    #[must_use]
    pub fn dirty_spans_since(&self, revision: u64) -> Vec<Range<usize>> {
        self.history
            .spans(revision, self.revision, self.records.len())
    }
}

fn validate(
    index: usize,
    old: Option<&MultiMesh3dInstance>,
    record: &MultiMesh3dInstance,
) -> Result<(), MultiMesh3dInstancesError> {
    if !record.color.is_finite()
        || !record.custom.is_finite()
        || (old.is_none_or(|old| old.transform != record.transform)
            && !valid_transform(&record.transform))
    {
        return Err(MultiMesh3dInstancesError::InvalidInstance(index));
    }
    Ok(())
}

fn valid_transform(transform: &Affine3A) -> bool {
    #[cfg(test)]
    tests::TRANSFORM_CHECKS.set(tests::TRANSFORM_CHECKS.get() + 1);
    let determinant = transform.matrix3.determinant();
    transform.is_finite()
        && determinant.is_finite()
        && determinant != 0.0
        && transform.inverse().is_finite()
}

fn next_revision() -> Result<u64, MultiMesh3dInstancesError> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
        value.checked_add(1)
    })
    .map_err(|_| MultiMesh3dInstancesError::RevisionExhausted)
}

impl SchemaValue for MultiMesh3dInstances {
    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Vec::<MultiMesh3dInstance>::value_shape()
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        self.records
            .iter()
            .map(SchemaValue::encode)
            .collect::<Result<_, _>>()
            .map(ComponentValue::List)
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        Self::new(Vec::<MultiMesh3dInstance>::decode(value, field)?)
            .map_err(|_| ComponentCodecError::invalid_field(field, "valid 3D mesh instances"))
    }
}

nara_reflect::__schema_postcard_methods! {
    impl nara_reflect::PostcardField for MultiMesh3dInstances {
        fn write<S: nara_reflect::__macro_support::postcard_serde::Serializer>(&self, serializer: S, depth: usize, budget: &mut nara_reflect::PostcardElementBudget) -> Result<S::Ok, S::Error> {
            nara_reflect::PostcardField::write(&self.records.to_vec(), serializer, depth, budget)
        }
        fn read<'de, D: nara_reflect::__macro_support::postcard_serde::Deserializer<'de>>(deserializer: D, depth: usize, budget: &mut nara_reflect::PostcardElementBudget) -> Result<Self, D::Error> {
            let records = <Vec<MultiMesh3dInstance> as nara_reflect::PostcardField>::read(deserializer, depth, budget)?;
            Self::new(records).map_err(nara_reflect::__macro_support::postcard_serde::de::Error::custom)
        }
    }
}

/// Transition to a coarser rigid mesh with the same vertex layout and topology.
#[derive(Clone, Debug, PartialEq, SchemaValue)]
pub struct MultiMeshLod3d {
    pub mesh: AssetSlot<MeshAsset>,
    /// Minimum world-space distance from the camera to the instance's bounds center.
    #[schema(default)]
    pub min_distance: f32,
    /// Optional upper bound on the projected diameter as a fraction of the viewport height.
    #[schema(default)]
    pub max_screen_fraction: Option<f32>,
}

impl MultiMeshLod3d {
    /// Up to two nested transitions, from the base mesh towards the coarsest detail.
    #[must_use]
    pub fn valid_levels(levels: &[Self]) -> bool {
        let mut previous = (0.0, f32::INFINITY);
        levels.len() <= 2
            && levels.iter().all(|level| {
                let start = (
                    level.min_distance,
                    level.max_screen_fraction.unwrap_or(f32::INFINITY),
                );
                let valid = start.0.is_finite()
                    && start.0 > 0.0
                    && start.0 >= previous.0
                    && start.1 <= previous.1
                    && level
                        .max_screen_fraction
                        .is_none_or(|fraction| fraction > 0.0 && fraction <= 1.0)
                    && start != previous;
                previous = start;
                valid
            })
    }
}

/// Dense instances sharing materials and a deformation pose in the entity's local space.
/// Attach a `StandardMaterial` or custom `Material3d` to use the renderer's usual material interface.
#[derive(Clone, Debug, PartialEq, Component, Schema)]
#[require(Transform3d)]
#[schema(id = "nara.MultiMesh3d", version = 1, group = "Rendering", validate = Self::validate)]
pub struct MultiMesh3d {
    pub mesh: AssetSlot<MeshAsset>,
    #[schema(default)]
    pub material: Option<AssetSlot<Material3dAsset>>,
    #[schema(default)]
    pub instances: MultiMesh3dInstances,
    /// Optional LOD transitions for indirect main draws and shadow passes.
    #[schema(default)]
    pub lods: Vec<MultiMeshLod3d>,
    /// Optional rigid indexed replacement for the far directional shadow cascade.
    /// Missing or incompatible publications fall back to the ordinary shadow LOD.
    #[schema(default)]
    pub shadow_proxy: Option<AssetSlot<MeshAsset>>,
    /// Nonnegative mesh-local padding applied to all bounds before instance placement.
    #[schema(default)]
    pub displacement_margin: f32,
    /// Limits drawing and shadow casting to a prefix of the dense records.
    #[schema(default)]
    pub visible_count: Option<u32>,
    #[schema(default = true)]
    pub cast_shadows: bool,
    #[schema(default = true)]
    pub receive_shadows: bool,
    #[schema(default = RenderLayerMask::DEFAULT)]
    pub layers: RenderLayerMask,
    #[schema(skip)]
    motion_revision: u64,
}

impl MultiMesh3d {
    #[must_use]
    pub fn with_visible_count(mut self, count: impl Into<Option<u32>>) -> Self {
        self.visible_count = count.into();
        self
    }

    render_setters!(
        with_cast_shadows(cast_shadows: bool),
        with_receive_shadows(receive_shadows: bool),
        with_displacement_margin(displacement_margin: f32),
    );

    /// Sets the batch mask. An ECS `RenderLayers` component on the entity overrides this mask.
    #[must_use]
    pub fn with_layer_mask(mut self, layers: impl Into<RenderLayerMask>) -> Self {
        self.layers = layers.into();
        self
    }

    /// Replaces the transitions. Call [`Self::validate`] to check authored thresholds.
    #[must_use]
    pub fn with_lods(mut self, lods: impl Into<Vec<MultiMeshLod3d>>) -> Self {
        self.lods = lods.into();
        self
    }

    #[must_use]
    pub fn with_shadow_proxy(mut self, mesh: impl Into<AssetSlot<MeshAsset>>) -> Self {
        self.shadow_proxy = Some(mesh.into());
        self
    }

    /// Check inline and resolved products against the same shadow vertex contract.
    pub fn valid_shadow_proxy(base: Option<&MeshAsset>, proxy: &MeshAsset) -> bool {
        let rigid = |mesh: &MeshAsset| {
            mesh.attributes().skin.is_none()
                && mesh.morph_targets().is_empty()
                && mesh.topology() == nara_asset::model::MeshTopology::TriangleList
        };
        rigid(proxy)
            && !proxy.indices().is_empty()
            && base.is_none_or(|mesh| rigid(mesh) && proxy.aux().is_some() == mesh.aux().is_some())
    }

    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        if let Some(proxy) = self.shadow_proxy.as_ref().and_then(AssetSlot::inline_asset)
            && !Self::valid_shadow_proxy(self.mesh.inline_asset().map(Arc::as_ref), proxy)
        {
            return Err(ComponentCodecError::invalid_field(
                "shadow_proxy",
                "a compatible rigid indexed triangle mesh",
            ));
        }
        if !MultiMeshLod3d::valid_levels(&self.lods) {
            return Err(ComponentCodecError::invalid_field(
                "lods",
                "up to two nested LOD transitions with finite positive thresholds",
            ));
        }
        if !self.displacement_margin.is_finite() || self.displacement_margin < 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "displacement_margin",
                "a finite nonnegative mesh-local margin",
            ));
        }
        Ok(())
    }

    /// Instances shared geometry directly, without registering it as an asset product.
    #[must_use]
    pub fn from_mesh(
        mesh: impl Into<std::sync::Arc<MeshAsset>>,
        instances: MultiMesh3dInstances,
    ) -> Self {
        Self::new(AssetSlot::inline(mesh), instances)
    }

    #[must_use]
    pub fn new(mesh: impl Into<AssetSlot<MeshAsset>>, instances: MultiMesh3dInstances) -> Self {
        Self {
            mesh: mesh.into(),
            instances,
            lods: Vec::new(),
            shadow_proxy: None,
            displacement_margin: 0.0,
            material: None,
            visible_count: None,
            cast_shadows: true,
            receive_shadows: true,
            layers: RenderLayerMask::DEFAULT,
            motion_revision: 0,
        }
    }

    #[must_use]
    pub fn visible_instances(&self) -> &[MultiMesh3dInstance] {
        let all = self.instances.as_slice();
        let count = self
            .visible_count
            .map_or(all.len(), |count| (count as usize).min(all.len()));
        &all[..count]
    }

    /// Discards previous instance poses after an explicit teleport or reordering.
    pub fn reset_motion_history(&mut self) {
        self.motion_revision = self.motion_revision.wrapping_add(1);
    }

    #[must_use]
    pub const fn motion_revision(&self) -> u64 {
        self.motion_revision
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        pub(super) static TRANSFORM_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn multimesh_revalidates_only_changed_transforms_but_checks_every_input() {
        let base = MultiMesh3dInstance::default();
        let tinted = MultiMesh3dInstance {
            color: Vec4::X,
            ..base
        };
        let mut data = MultiMesh3dInstances::new(vec![base; 3]).unwrap();
        assert_eq!(TRANSFORM_CHECKS.replace(0), 3);
        data.set_range(0, &[base; 3]).unwrap();
        data.set_ranges(&[(0, &[tinted]), (2, &[tinted])]).unwrap();
        assert_eq!(TRANSFORM_CHECKS.get(), 0);

        let saved = data.clone();
        for invalid in [
            MultiMesh3dInstance {
                color: Vec4::splat(f32::INFINITY),
                ..base
            },
            MultiMesh3dInstance {
                custom: Vec4::NAN,
                ..base
            },
            MultiMesh3dInstance {
                transform: Affine3A::from_scale(nara_core::Vec3::ZERO),
                ..base
            },
        ] {
            assert_eq!(
                data.set_ranges(&[(0, &[base, invalid]), (1, &[tinted])]),
                Err(MultiMesh3dInstancesError::InvalidInstance(1))
            );
            assert_eq!(data.revision(), saved.revision());
            assert!(std::ptr::eq(data.as_slice(), saved.as_slice()));
        }
        assert_eq!(TRANSFORM_CHECKS.replace(0), 1);
        let moved = MultiMesh3dInstance {
            transform: Affine3A::from_translation(nara_core::Vec3::X),
            ..base
        };
        data.set_range(0, &[base, moved, tinted]).unwrap();
        assert_eq!(TRANSFORM_CHECKS.get(), 1);
    }

    #[test]
    fn shadow_proxy_round_trips_products_and_rejects_incompatible_streams() {
        use nara_asset::model::{Indices, MeshTopology};
        use nara_core::Vec3;
        let product = |id: &str| nara_asset::AssetProductRef::primary(id.parse().unwrap());
        let batch = MultiMesh3d::new(
            product("7eccb479-9efa-4285-a831-b0e980e6bac8"),
            Default::default(),
        );
        assert!(batch.shadow_proxy.is_none());
        let batch = batch.with_shadow_proxy(product("14cdaaaf-d711-46ba-802b-8ecfa97c72ff"));
        let encoded = batch.encode_component().unwrap();
        assert_eq!(
            MultiMesh3d::decode_component((&encoded).into()).unwrap(),
            batch
        );
        let line = MeshAsset::from_streams(
            vec![Vec3::ZERO, Vec3::X],
            Indices::U32(vec![0, 1]),
            Default::default(),
            MeshTopology::LineList,
            vec![],
        )
        .unwrap();
        let invalid = batch.with_shadow_proxy(Arc::new(line));
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn multimesh_schema_rejects_invalid_lods_and_displacement_margin() {
        let mesh = nara_asset::AssetProductRef::primary(
            "7eccb479-9efa-4285-a831-b0e980e6bac8".parse().unwrap(),
        );
        let mut batch = MultiMesh3d::new(mesh, Default::default());
        let level = |min_distance, max_screen_fraction| MultiMeshLod3d {
            mesh: mesh.into(),
            min_distance,
            max_screen_fraction,
        };
        let near = level(8.0, Some(0.75));
        let far = level(16.0, Some(0.25));
        for lods in [
            vec![near.clone(), far.clone(), level(32.0, Some(0.1))],
            vec![far.clone(), near.clone()],
            vec![near.clone(), level(16.0, Some(0.9))],
            vec![level(0.0, Some(0.5))],
            vec![level(-1.0, None)],
            vec![level(f32::INFINITY, None)],
            vec![level(2.0, Some(0.0))],
            vec![level(2.0, Some(f32::NAN))],
        ] {
            batch.lods = lods;
            assert!(batch.validate().is_err());
            assert!(batch.encode_component().is_err());
        }
        batch.lods = vec![near, far];
        for margin in [-0.1, f32::NAN, f32::INFINITY] {
            batch.displacement_margin = margin;
            assert!(batch.encode_component().is_err());
        }
        batch.displacement_margin = 0.1;
        let encoded = batch.encode_component().unwrap();
        assert_eq!(
            MultiMesh3d::decode_component((&encoded).into()).unwrap(),
            batch
        );
    }
}
