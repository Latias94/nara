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
use nara_scene::spatial::Transform;

use nara_render_data::dirty_revision::DirtyRevisionHistory;

/// A sparse, scoped write set for 3D mesh instances. Repeated writes to one ordinal compose in call order.
pub struct MultiMesh3dBatch<'a>(nara_render_data::MultiMeshBatch<'a, MultiMesh3dInstance>);

impl<'a> std::ops::Deref for MultiMesh3dBatch<'a> {
    type Target = nara_render_data::MultiMeshBatch<'a, MultiMesh3dInstance>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for MultiMesh3dBatch<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl MultiMesh3dBatch<'_> {
    pub fn set_transform(&mut self, index: usize, transform: Affine3A) {
        self.0.update(index, |slot| slot.transform = transform);
    }

    pub fn set_color(&mut self, index: usize, color: Vec4) {
        self.0.update(index, |slot| slot.color = color);
    }
}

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
        let bounds_bits =
            |bounds: Aabb3d| [bounds.min(), bounds.max()].map(|p| p.to_array().map(f32::to_bits));
        self.transform.to_cols_array().map(f32::to_bits)
            == other.transform.to_cols_array().map(f32::to_bits)
            && self.bounds.map(bounds_bits) == other.bounds.map(bounds_bits)
            && self.same_lanes(other)
    }
}

impl MultiMesh3dInstance {
    // Geometry uses numerical equality to preserve clean rows across signed-zero edits.
    // Shader inputs are raw lanes, so a sign-bit change there must reach the GPU.
    fn same_upload(&self, other: &Self) -> bool {
        self.transform == other.transform && self.bounds == other.bounds && self.same_lanes(other)
    }
    fn same_lanes(&self, other: &Self) -> bool {
        self.color.to_array().map(f32::to_bits) == other.color.to_array().map(f32::to_bits)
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
    geometry_revision: u64,
    geometry_history: DirtyRevisionHistory,
    pending: Vec<(usize, MultiMesh3dInstance)>,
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
        let revision = next_revision()?;
        Ok(Self {
            records,
            revision,
            geometry_revision: revision,
            ..Self::default()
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

    #[must_use]
    pub fn dirty_stats(&self) -> nara_render_data::DirtyRevisionStats {
        self.history.dirty_stats()
    }

    /// Rebuilds all records and invalidates existing baselines, retaining diagnostics.
    pub fn replace_all(
        &mut self,
        records: impl Into<Arc<[MultiMesh3dInstance]>>,
    ) -> Result<(), MultiMesh3dInstancesError> {
        let mut next = Self::new(records)?;
        let resized = self.as_slice().len() != next.as_slice().len();
        next.history.inherit_stats(self.dirty_stats(), resized);
        *self = next;
        Ok(())
    }

    /// Stages edits by ordinal and validates the final record at each touched slot.
    /// Any out-of-range write or invalid final record rejects the entire transaction.
    pub fn edit_batch(
        &mut self,
        edit: impl FnOnce(&mut MultiMesh3dBatch<'_>),
    ) -> Result<(), MultiMesh3dInstancesError> {
        let mut batch = MultiMesh3dBatch(nara_render_data::MultiMeshBatch::new(self.as_slice()));
        edit(&mut batch);
        let staged = batch
            .0
            .finish()
            .map_err(|_| MultiMesh3dInstancesError::OutOfRange)?;
        staged.commit(|ranges| self.set_ranges(ranges))
    }

    pub fn set_if_changed(
        &mut self,
        index: usize,
        instance: MultiMesh3dInstance,
    ) -> Result<bool, MultiMesh3dInstancesError> {
        let old = self.slot(index)?;
        if old.same_upload(&instance) {
            return Ok(false);
        }
        validate(index, Some(&old), &instance)?;
        let revision = next_revision()?;
        Arc::make_mut(&mut self.records)[index] = instance;
        self.history
            .record_indices(self.revision, std::iter::once(index));
        self.revision = revision;
        if old.transform != instance.transform || old.bounds != instance.bounds {
            self.geometry_history
                .record_indices(self.geometry_revision, std::iter::once(index));
            self.geometry_revision = revision;
        }
        Ok(true)
    }

    fn slot(&self, index: usize) -> Result<MultiMesh3dInstance, MultiMesh3dInstancesError> {
        self.records
            .get(index)
            .copied()
            .ok_or(MultiMesh3dInstancesError::OutOfRange)
    }

    pub fn set_transform_if_changed(
        &mut self,
        index: usize,
        transform: Affine3A,
    ) -> Result<bool, MultiMesh3dInstancesError> {
        let mut instance = self.slot(index)?;
        instance.transform = transform;
        self.set_if_changed(index, instance)
    }

    pub fn set_color_if_changed(
        &mut self,
        index: usize,
        color: Vec4,
    ) -> Result<bool, MultiMesh3dInstancesError> {
        let mut instance = self.slot(index)?;
        instance.color = color;
        self.set_if_changed(index, instance)
    }

    /// Streams a single pass into reusable scratch for changed slots only. Invalid
    /// input leaves both records and revisions intact. Publishes at most one edit.
    pub fn sync_slots<I>(
        &mut self,
        start: usize,
        instances: I,
    ) -> Result<usize, MultiMesh3dInstancesError>
    where
        I: IntoIterator<Item = MultiMesh3dInstance>,
    {
        if start > self.records.len() {
            return Err(MultiMesh3dInstancesError::OutOfRange);
        }
        let mut pending = std::mem::take(&mut self.pending);
        for (index, instance) in (start..).zip(instances) {
            let old = self.slot(index)?;
            if !old.same_upload(&instance) {
                validate(index, Some(&old), &instance)?;
                pending.push((index, instance));
            }
        }
        let count = pending.len();
        if count > 0 {
            let revision = next_revision()?;
            let mut geometry = pending
                .iter()
                .filter_map(|&(index, instance)| {
                    let old = self.records[index];
                    (old.transform != instance.transform || old.bounds != instance.bounds)
                        .then_some(index)
                })
                .peekable();
            if geometry.peek().is_some() {
                self.geometry_history
                    .record_indices(self.geometry_revision, geometry);
                self.geometry_revision = revision;
            }
            self.history
                .record_indices(self.revision, pending.iter().map(|&(index, _)| index));
            self.revision = revision;
            let records = Arc::make_mut(&mut self.records);
            for (index, instance) in pending.drain(..) {
                records[index] = instance;
            }
        }
        self.pending = pending;
        Ok(count)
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
        let mut end = 0;
        let mut ordered = true;
        for &(first, values) in edits {
            ordered &= first >= end;
            end = first
                .checked_add(values.len())
                .filter(|&i| i <= self.records.len())
                .ok_or(MultiMesh3dInstancesError::OutOfRange)?;
            for (index, value) in (first..).zip(values) {
                validate(index, Some(&self.records[index]), value)?;
            }
        }
        let values = edits
            .iter()
            .flat_map(|&(first, values)| (first..).zip(values.iter().copied()));
        if ordered {
            return self.apply_records(values);
        }
        let final_values: std::collections::BTreeMap<_, _> = values.collect();
        self.apply_records(final_values.iter().map(|(&i, &v)| (i, v)))
    }

    fn apply_records(
        &mut self,
        changes: impl Iterator<Item = (usize, MultiMesh3dInstance)> + Clone,
    ) -> Result<(), MultiMesh3dInstancesError> {
        let mut geometry = Vec::new();
        let mut spans = Vec::new();
        for (index, new) in changes.clone() {
            let old = &self.records[index];
            if !old.same_upload(&new) {
                extend_span(&mut spans, index);
            }
            if old.transform != new.transform || old.bounds != new.bounds {
                extend_span(&mut geometry, index);
            }
        }
        if spans.is_empty() {
            return Ok(());
        }
        let revision = next_revision()?;
        let records = Arc::make_mut(&mut self.records);
        for (index, new) in changes {
            if !records[index].same_upload(&new) {
                records[index] = new;
            }
        }
        if !geometry.is_empty() {
            self.geometry_history
                .record(self.geometry_revision, geometry);
            self.geometry_revision = revision;
        }
        self.history.record(self.revision, spans);
        self.revision = revision;
        Ok(())
    }

    /// Tracks transforms and local bounds independently of appearance changes.
    #[must_use]
    pub const fn geometry_revision(&self) -> u64 {
        self.geometry_revision
    }

    /// Uses a previous geometry revision. Unrelated or expired histories require a full refresh.
    #[must_use]
    pub fn geometry_spans_since(&self, revision: u64) -> Vec<Range<usize>> {
        self.geometry_history
            .spans(revision, self.geometry_revision, self.records.len())
    }

    pub fn set_colors(
        &mut self,
        first: usize,
        colors: &[Vec4],
    ) -> Result<(), MultiMesh3dInstancesError> {
        self.set_color_ranges(&[(first, colors)])
    }

    /// Atomically updates finite tints. Later entries win overlaps.
    pub fn set_color_ranges(
        &mut self,
        edits: &[(usize, &[Vec4])],
    ) -> Result<(), MultiMesh3dInstancesError> {
        self.edit_field(edits, |v| v, |r| r.color, |r, v| r.color = v)
    }

    /// Updates custom float bit patterns atomically. All lanes must decode to finite floats.
    pub fn set_custom_ranges(
        &mut self,
        edits: &[(usize, &[[u32; 4]])],
    ) -> Result<(), MultiMesh3dInstancesError> {
        self.edit_field(
            edits,
            |bits| Vec4::from_array(bits.map(f32::from_bits)),
            |r| r.custom,
            |r, v| r.custom = v,
        )
    }

    fn edit_field<T: Copy>(
        &mut self,
        edits: &[(usize, &[T])],
        decode: impl Fn(T) -> Vec4,
        read: impl Fn(&MultiMesh3dInstance) -> Vec4,
        write: impl Fn(&mut MultiMesh3dInstance, Vec4),
    ) -> Result<(), MultiMesh3dInstancesError> {
        use MultiMesh3dInstancesError::{InvalidInstance, OutOfRange};
        let mut end = 0;
        let mut ordered = true;
        for &(first, values) in edits {
            ordered &= first >= end;
            end = first
                .checked_add(values.len())
                .filter(|&i| i <= self.records.len())
                .ok_or(OutOfRange)?;
            if let Some(i) = values.iter().position(|&v| !decode(v).is_finite()) {
                return Err(InvalidInstance(first + i));
            }
        }
        // Stream ordered edits directly. Resolve overlaps before comparing or taking a COW copy.
        let values = edits
            .iter()
            .flat_map(|&(first, values)| (first..).zip(values.iter().copied().map(&decode)));
        if ordered {
            return self.apply_field(values, read, write);
        }
        let final_values: std::collections::BTreeMap<_, _> = values.collect();
        self.apply_field(final_values.iter().map(|(&i, &v)| (i, v)), read, write)
    }

    fn apply_field(
        &mut self,
        changes: impl Iterator<Item = (usize, Vec4)> + Clone,
        read: impl Fn(&MultiMesh3dInstance) -> Vec4,
        write: impl Fn(&mut MultiMesh3dInstance, Vec4),
    ) -> Result<(), MultiMesh3dInstancesError> {
        let mut spans = Vec::new();
        for (index, value) in changes.clone() {
            if read(&self.records[index]).to_array().map(f32::to_bits)
                != value.to_array().map(f32::to_bits)
            {
                extend_span(&mut spans, index);
            }
        }
        if spans.is_empty() {
            return Ok(());
        }
        let revision = next_revision()?;
        let records = Arc::make_mut(&mut self.records);
        for (index, value) in changes {
            write(&mut records[index], value);
        }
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

    /// Sorted disjoint changes across up to the last 512 edits, including hidden instances,
    /// capped at 2,048 total stored spans (oldest edits are evicted when either cap is exceeded).
    /// An edit with more than 256 disjoint spans greedily coalesces its smallest gaps down to 256.
    /// Unknown or expired revisions require the entire current slice.
    #[must_use]
    pub fn dirty_spans_since(&self, revision: u64) -> Vec<Range<usize>> {
        self.history
            .spans(revision, self.revision, self.records.len())
    }
}

fn extend_span(spans: &mut Vec<Range<usize>>, index: usize) {
    if let Some(last) = spans.last_mut()
        && last.end == index
    {
        last.end += 1;
    } else {
        spans.push(index..index + 1);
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

/// Transition to a coarser rigid mesh with independent vertex streams.
#[derive(Clone, Debug, PartialEq, SchemaValue)]
pub struct MultiMeshLod3d {
    /// Overrides both the host material and its ECS shader for this level.
    #[schema(default)]
    pub material: Option<AssetSlot<Material3dAsset>>,
    pub mesh: AssetSlot<MeshAsset>,
    /// Minimum world-space distance from the camera to the instance's bounds center.
    #[schema(default)]
    pub min_distance: f32,
    /// Optional upper bound on the projected diameter as a fraction of the viewport height.
    #[schema(default)]
    pub max_screen_fraction: Option<f32>,
}

impl MultiMeshLod3d {
    /// Up to three nested transitions, from the base mesh towards the coarsest detail.
    #[must_use]
    pub fn valid_levels(levels: &[Self]) -> bool {
        let mut previous = (0.0, f32::INFINITY);
        levels.len() <= 3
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
/// Attach a `StandardMaterial` or custom `ShaderMaterial3d` to use the renderer's usual material interface.
#[derive(Clone, Debug, PartialEq, Component, Schema)]
#[require(Transform)]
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
    /// Optional final distance cutoff centered on the same transition width as LODs.
    #[schema(default)]
    pub max_distance: Option<f32>,
    /// Nonnegative world-space hysteresis deadband guarding indirect LOD threshold reversals.
    #[schema(default)]
    pub lod_hysteresis: f32,
    /// Nonnegative world-space screen-door cross-fade width centered on indirect LOD cutoffs.
    #[schema(default)]
    pub lod_transition_width: f32,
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
    pub fn dirty_stats(&self) -> nara_render_data::DirtyRevisionStats {
        self.instances.dirty_stats()
    }

    /// See [MultiMesh3dInstances::edit_batch].
    pub fn edit_batch(
        &mut self,
        edit: impl FnOnce(&mut MultiMesh3dBatch<'_>),
    ) -> Result<(), MultiMesh3dInstancesError> {
        self.instances.edit_batch(edit)
    }

    #[must_use]
    pub fn with_visible_count(mut self, count: impl Into<Option<u32>>) -> Self {
        self.visible_count = count.into();
        self
    }

    render_setters!(
        with_cast_shadows(cast_shadows: bool),
        with_receive_shadows(receive_shadows: bool),
        with_displacement_margin(displacement_margin: f32),
        with_lod_hysteresis(lod_hysteresis: f32),
        with_lod_transition_width(lod_transition_width: f32),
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
    pub fn with_max_distance(mut self, distance: impl Into<Option<f32>>) -> Self {
        self.max_distance = distance.into();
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
                "up to three nested LOD transitions with finite positive thresholds",
            ));
        }
        if self.max_distance.is_some_and(|d| {
            !d.is_finite()
                || d <= 0.0
                || self.lods.last().is_some_and(|last| {
                    d <= last.min_distance || d - last.min_distance < self.lod_transition_width
                })
        }) {
            return Err(ComponentCodecError::invalid_field(
                "max_distance",
                "a finite positive cutoff beyond the last LOD transition band",
            ));
        }
        if !self.displacement_margin.is_finite() || self.displacement_margin < 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "displacement_margin",
                "a finite nonnegative mesh-local margin",
            ));
        }
        if !self.lod_hysteresis.is_finite() || self.lod_hysteresis < 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "lod_hysteresis",
                "a finite nonnegative hysteresis distance",
            ));
        }
        if !self.lod_transition_width.is_finite() || self.lod_transition_width < 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "lod_transition_width",
                "a finite nonnegative cross-fade transition width",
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
            max_distance: None,
            lod_hysteresis: 0.0,
            lod_transition_width: 0.0,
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
    fn streamed_slots_preserve_idle_storage_and_coalesce_changes() {
        let base = MultiMesh3dInstance::default();
        let mut data = MultiMesh3dInstances::new(vec![base; 512]).unwrap();
        let original = data.clone();
        let before = data.revision();
        assert!(!data.set_if_changed(0, base).unwrap());
        assert_eq!(data.sync_slots(0, [base; 512]), Ok(0));
        assert_eq!(data.revision(), before);
        assert!(data.dirty_spans_since(before).is_empty());
        assert!(data.geometry_spans_since(before).is_empty());
        assert!(std::ptr::eq(data.as_slice(), original.as_slice()));

        let moved = MultiMesh3dInstance {
            transform: Affine3A::from_translation(nara_core::Vec3::X),
            ..base
        };
        let stream = (0..512).map(|index| if index < 256 { moved } else { base });
        assert_eq!(data.sync_slots(0, stream), Ok(256));
        assert_eq!(
            data.dirty_spans_since(before),
            std::iter::once(0..256).collect::<Vec<_>>()
        );
        assert_eq!(
            data.geometry_spans_since(before),
            data.dirty_spans_since(before)
        );
        assert_eq!(original.as_slice()[0], base);
        let scratch = data.pending.as_ptr();
        let storage = data.as_slice().as_ptr();
        assert_eq!(data.sync_slots(0, [base; 256]), Ok(256));
        assert_eq!(data.pending.as_ptr(), scratch);
        assert_eq!(data.as_slice().as_ptr(), storage);
    }

    #[test]
    fn slot_edits_separate_geometry_and_appearance_and_reject_partial_writes() {
        use MultiMesh3dInstancesError::{InvalidInstance, OutOfRange};
        let base = MultiMesh3dInstance::default();
        let mut data = MultiMesh3dInstances::new(vec![base; 6]).unwrap();
        let before = data.revision();
        let tint = MultiMesh3dInstance {
            color: Vec4::X,
            ..base
        };
        assert_eq!(data.set_if_changed(6, base), Err(OutOfRange));
        assert_eq!(data.set_color_if_changed(6, Vec4::X), Err(OutOfRange));
        assert_eq!(data.sync_slots(usize::MAX, []), Err(OutOfRange));
        assert_eq!(data.sync_slots(5, [tint, base]), Err(OutOfRange));
        let invalid = MultiMesh3dInstance {
            custom: Vec4::NAN,
            ..base
        };
        assert_eq!(data.sync_slots(2, [tint, invalid]), Err(InvalidInstance(3)));
        assert_eq!(data.revision(), before);
        assert_eq!(data.as_slice(), &[base; 6]);
        assert_eq!(data.sync_slots(1, [tint, base, tint, tint]), Ok(3));
        assert_eq!(data.dirty_spans_since(before), [1..2, 3..5]);
        assert!(!data.set_color_if_changed(1, Vec4::X).unwrap());
        assert!(data.set_color_if_changed(1, Vec4::Y).unwrap());
        assert_eq!(data.geometry_revision(), before);
        let transform = Affine3A::from_translation(nara_core::Vec3::Y);
        assert!(data.set_transform_if_changed(2, transform).unwrap());
        assert!(!data.set_transform_if_changed(2, transform).unwrap());
        assert_eq!(
            data.geometry_spans_since(before).as_slice(),
            std::slice::from_ref(&(2..3))
        );
    }

    #[test]
    fn appearance_ranges_are_atomic_bit_exact_and_independent_of_geometry() {
        let base = MultiMesh3dInstance::default();
        let mut data = MultiMesh3dInstances::new(vec![base; 5]).unwrap();
        let original = data.clone();
        let geometry = data.geometry_revision();
        let negative_zero = [0x8000_0000, 0, 0, 0];
        assert_eq!(
            data.set_colors(usize::MAX, &[Vec4::X]),
            Err(MultiMesh3dInstancesError::OutOfRange)
        );
        assert_eq!(
            data.set_color_ranges(&[(0, &[Vec4::X, Vec4::NAN]), (1, &[Vec4::Y])]),
            Err(MultiMesh3dInstancesError::InvalidInstance(1))
        );
        assert_eq!(
            data.set_custom_ranges(&[(3, &[[f32::INFINITY.to_bits(); 4]])]),
            Err(MultiMesh3dInstancesError::InvalidInstance(3))
        );
        data.set_color_ranges(&[(1, &[Vec4::X]), (1, &[Vec4::ONE])])
            .unwrap();
        assert_eq!(data.revision(), original.revision());
        assert!(std::ptr::eq(data.as_slice(), original.as_slice()));
        data.set_color_ranges(&[(4, &[Vec4::X]), (0, &[Vec4::Y, Vec4::Y]), (1, &[Vec4::ONE])])
            .unwrap();
        data.set_custom_ranges(&[(1, &[negative_zero])]).unwrap();
        assert_eq!(data.as_slice()[1].custom.x.to_bits(), negative_zero[0]);
        assert_eq!(data.dirty_spans_since(original.revision()), [0..2, 4..5]);
        assert_eq!(data.geometry_revision(), geometry);
        assert_eq!(original.as_slice(), &[base; 5]);
        let moved = MultiMesh3dInstance {
            transform: Affine3A::from_translation(nara_core::Vec3::X),
            ..base
        };
        let bounded = MultiMesh3dInstance {
            bounds: Aabb3d::new(nara_core::Vec3::ZERO, nara_core::Vec3::ONE),
            ..base
        };
        data.set_ranges(&[(0, &[moved, moved, bounded]), (0, &[base])])
            .unwrap();
        assert_eq!(
            data.geometry_spans_since(geometry).as_slice(),
            std::slice::from_ref(&(1..3))
        );
        let next = data.geometry_revision();
        for i in 0..40 {
            data.set_colors(2, &[Vec4::splat(i as f32)]).unwrap();
        }
        assert!(data.geometry_spans_since(next).is_empty());
        assert_eq!(
            data.geometry_spans_since(geometry).as_slice(),
            std::slice::from_ref(&(1..3))
        );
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
            material: None,
            mesh: mesh.into(),
            min_distance,
            max_screen_fraction,
        };
        let near = level(8.0, Some(0.75));
        let far = level(16.0, Some(0.25));
        for lods in [
            vec![
                near.clone(),
                far.clone(),
                level(32.0, Some(0.1)),
                level(48., Some(0.05)),
            ],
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
        batch.lods = vec![near, far, level(32., Some(0.1))];
        batch.lod_transition_width = 4.;
        for d in [0., -1., f32::NAN, f32::INFINITY, 32., 35.99] {
            assert!(batch.clone().with_max_distance(d).validate().is_err());
        }
        batch.max_distance = Some(36.);
        batch.validate().unwrap();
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

    #[test]
    fn scattered_brush_publishes_one_sparse_record_without_writing_gaps() {
        use nara_core::Vec3;
        use nara_render_data::DirtyRevisionStats;

        let mut expected = vec![MultiMesh3dInstance::default(); 4800];
        let mut data = MultiMesh3dInstances::new(expected.clone()).unwrap();
        let before = data.revision();
        data.edit_batch(|batch| {
            for i in (0..600).rev() {
                let index = i * 8;
                let transform = Affine3A::from_translation(Vec3::splat((i + 1) as f32));
                let color = Vec4::new(i as f32, -0.0, 0.5, 1.0);
                batch.set_color(index, Vec4::ZERO);
                batch.set_transform(index, transform);
                batch.set_color(index, color);
                expected[index].transform = transform;
                expected[index].color = color;
            }
        })
        .unwrap();
        let spans = data.dirty_spans_since(before);
        assert_eq!(spans.len(), 256);
        assert!(spans.iter().map(|s| s.len()).sum::<usize>() < expected.len());
        assert_eq!(data.geometry_spans_since(before), spans);
        assert_eq!(
            data.dirty_stats(),
            DirtyRevisionStats {
                sparse_commits: 1,
                coalesced_intervals: 256,
                ..Default::default()
            }
        );
        for (actual, expected) in data.as_slice().iter().zip(expected) {
            assert_eq!(
                actual.transform.to_cols_array().map(f32::to_bits),
                expected.transform.to_cols_array().map(f32::to_bits)
            );
            assert_eq!(
                actual.color.to_array().map(f32::to_bits),
                expected.color.to_array().map(f32::to_bits)
            );
        }
    }

    #[test]
    fn evictions_and_replacements_report_the_invalidated_baseline() {
        use nara_render_data::{DirtyRevisionStats, FullFallbackReason};

        let mut data = MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default(); 4]).unwrap();
        let original = data.clone();
        for n in 0..513 {
            data.set_color_if_changed(1, Vec4::splat((n + 2) as f32))
                .unwrap();
        }
        assert_eq!(original.dirty_stats(), DirtyRevisionStats::default());
        assert_eq!(data.dirty_range_since(original.revision()), 0..4);
        assert_eq!(data.dirty_stats().full_fallbacks, 1);
        assert_eq!(
            data.dirty_stats().last_fallback_reason,
            Some(FullFallbackReason::HistoryOverflow)
        );
        data.replace_all(vec![MultiMesh3dInstance::default(); 4])
            .unwrap();
        assert_eq!(
            data.dirty_stats().last_fallback_reason,
            Some(FullFallbackReason::Reset)
        );
        data.replace_all(vec![MultiMesh3dInstance::default(); 512])
            .unwrap();
        assert_eq!(
            data.dirty_stats().last_fallback_reason,
            Some(FullFallbackReason::StructuralResize)
        );
        for n in 0..9 {
            data.edit_batch(|batch| {
                for index in (0..512).step_by(2) {
                    batch.set_color(index, Vec4::splat((n + 2) as f32));
                }
            })
            .unwrap();
        }
        assert_eq!(data.dirty_stats().full_fallbacks, 4);
        assert_eq!(
            data.dirty_stats().last_fallback_reason,
            Some(FullFallbackReason::IntervalBudgetExceeded)
        );
    }
}
