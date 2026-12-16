use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use nara_ecs::bevy_ecs::world::WorldId;

use crate::gpu::{
    GpuContext, GpuEpoch, GpuSubmission, GpuWorkStatus, GraphResourceKey, GraphTexture,
    PooledTextureDescriptor, TextureCache, TextureLease, WgpuNativeWorkStats, WgpuRenderError,
};

const MAX_FIELD_PAIRS: usize = 64;

/// One version of a renderer-owned world field. Tile IDs have feature-defined meaning.
#[derive(Clone, Copy)]
pub struct SubmissionFieldTexture<'a> {
    pub texture: GraphTexture<'a>,
    pub generation: u64,
    pub dirty_tiles: &'a [u32],
}

#[derive(Clone)]
pub(in crate::gpu) struct FieldTextureBinding {
    lease: Arc<TextureLease>,
    generation: u64,
    dirty_tiles: Arc<Vec<u32>>,
}

impl FieldTextureBinding {
    fn new(lease: Arc<TextureLease>) -> Self {
        Self {
            lease,
            generation: 0,
            dirty_tiles: Arc::default(),
        }
    }

    pub(in crate::gpu) fn view(&self) -> SubmissionFieldTexture<'_> {
        SubmissionFieldTexture {
            texture: GraphTexture {
                target: self.lease.target(),
                texture: self.lease.texture(),
                allocation_id: Some(self.lease.allocation_id()),
            },
            generation: self.generation,
            dirty_tiles: &self.dirty_tiles,
        }
    }
}

struct FieldPair {
    slots: [FieldTextureBinding; 2],
    front: usize,
}

impl FieldPair {
    fn back(&self) -> &FieldTextureBinding {
        &self.slots[1 - self.front]
    }
}

#[derive(Default)]
struct Field {
    resident: Option<FieldPair>,
    replacement: Option<FieldPair>,
    in_flight: VecDeque<GpuSubmission>,
    written: bool,
}

impl Field {
    fn committed(&self) -> Option<&FieldTextureBinding> {
        self.resident.as_ref().map(|pair| &pair.slots[pair.front])
    }

    fn staging(&self) -> Option<&FieldPair> {
        self.replacement.as_ref().or(self.resident.as_ref())
    }

    fn settle(&mut self) {
        while let Some(front) = self.in_flight.front() {
            match front.status() {
                GpuWorkStatus::Pending => break,
                GpuWorkStatus::Complete => {
                    self.in_flight.pop_front();
                }
                GpuWorkStatus::Failed | GpuWorkStatus::Cancelled => {
                    self.in_flight.pop_front();
                    self.resident = None;
                    self.replacement = None;
                }
            }
        }
    }
}

/// Keeps the last verified field version while a submission is writing the other half.
pub(in crate::gpu) struct SubmissionFields {
    scope: Option<(WorldId, GpuEpoch)>,
    fields: HashMap<GraphResourceKey, Field>,
    textures: TextureCache,
}

impl Default for SubmissionFields {
    fn default() -> Self {
        let textures = TextureCache::with_max_active(2 * MAX_FIELD_PAIRS);
        textures.set_idle_budget_bytes(0);
        Self {
            scope: None,
            fields: HashMap::new(),
            textures,
        }
    }
}

impl SubmissionFields {
    pub(in crate::gpu) fn begin(&mut self, world: WorldId, epoch: GpuEpoch) {
        if self.scope.is_some_and(|(_, previous)| previous != epoch) {
            self.textures.reset();
        }
        if self.scope != Some((world, epoch)) {
            self.fields.clear();
            self.scope = Some((world, epoch));
        }
        self.settle();
    }

    pub(in crate::gpu) fn active_textures(&self) -> usize {
        self.textures.residency().1
    }

    pub(in crate::gpu) fn retire(&mut self, key: GraphResourceKey) -> bool {
        self.fields.remove(&key).is_some()
    }

    pub(in crate::gpu) fn prune_scopes(&mut self, active: impl Fn(GraphResourceKey) -> bool) {
        self.fields
            .retain(|&key, field| !key.is_scoped() || active(key) || !field.in_flight.is_empty());
    }

    pub(in crate::gpu) fn check_updates(
        &mut self,
        world: WorldId,
        epoch: GpuEpoch,
        active: impl Fn(GraphResourceKey) -> bool,
        updates: impl Iterator<Item = (GraphResourceKey, PooledTextureDescriptor)>,
        mut committed_only: impl Iterator<Item = GraphResourceKey>,
    ) -> Result<(), WgpuRenderError> {
        if self.scope != Some((world, epoch)) {
            if let Some(key) = committed_only.next() {
                return Err(unavailable(key));
            }
            if updates.count() > MAX_FIELD_PAIRS {
                return Err(WgpuRenderError::Capacity("world field texture pairs"));
            }
            return Ok(());
        }
        self.settle();
        for key in committed_only {
            if self.committed(key).is_none() {
                return Err(unavailable(key));
            }
        }
        let resident = self
            .fields
            .iter()
            .filter(|&(&key, field)| {
                (!key.is_scoped() || active(key) || !field.in_flight.is_empty())
                    && field.resident.is_some()
            })
            .count();
        let mut replacements = 0;
        for (key, descriptor) in updates {
            let field = self.fields.get(&key);
            let descriptor = descriptor.normalized();
            let matches = |slot: &FieldTextureBinding| slot.lease.descriptor() == descriptor;
            if !field.is_some_and(|field| field.committed().is_some_and(matches)) {
                replacements += 1;
            }
        }
        if resident + replacements > MAX_FIELD_PAIRS {
            return Err(WgpuRenderError::Capacity("world field texture pairs"));
        }
        let prunable_textures = self
            .fields
            .iter()
            .filter(|&(&key, field)| key.is_scoped() && !active(key) && field.in_flight.is_empty())
            .map(|(_, field)| {
                2 * (usize::from(field.resident.is_some())
                    + usize::from(field.replacement.is_some()))
            })
            .sum::<usize>();
        self.textures
            .check_available((2 * replacements).saturating_sub(prunable_textures))
    }

    pub(in crate::gpu) fn reserve_updates(
        &self,
        updates: impl Iterator<Item = (GraphResourceKey, PooledTextureDescriptor)>,
    ) -> Result<(), WgpuRenderError> {
        let resident = self
            .fields
            .values()
            .filter(|field| field.resident.is_some())
            .count();
        let mut replacements = 0;
        for (key, descriptor) in updates {
            let field = self.fields.get(&key);
            let descriptor = descriptor.normalized();
            let matches = |slot: &FieldTextureBinding| slot.lease.descriptor() == descriptor;
            if !field.is_some_and(|field| field.committed().is_some_and(matches)) {
                replacements += 1;
            }
        }
        if resident + replacements > MAX_FIELD_PAIRS {
            return Err(WgpuRenderError::Capacity("world field texture pairs"));
        }
        self.textures.check_available(2 * replacements)
    }

    pub(in crate::gpu) fn prepare(
        &mut self,
        gpu: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        key: GraphResourceKey,
        descriptor: PooledTextureDescriptor,
    ) -> Result<(), WgpuRenderError> {
        let field = self.fields.entry(key).or_default();
        let descriptor = descriptor.normalized();
        if field
            .committed()
            .is_none_or(|slot| slot.lease.descriptor() != descriptor)
        {
            field.replacement = Some(FieldPair {
                slots: [
                    FieldTextureBinding::new(self.textures.acquire(gpu, descriptor, work)?),
                    FieldTextureBinding::new(self.textures.acquire(gpu, descriptor, work)?),
                ],
                front: 0,
            });
        }
        Ok(())
    }

    pub(in crate::gpu) fn committed(&self, key: GraphResourceKey) -> Option<&FieldTextureBinding> {
        self.fields.get(&key)?.committed()
    }

    pub(in crate::gpu) fn staging(&self, key: GraphResourceKey) -> Option<GraphTexture<'_>> {
        Some(self.fields.get(&key)?.staging()?.back().view().texture)
    }

    pub(in crate::gpu) fn publish_write(
        &mut self,
        key: GraphResourceKey,
        dirty_tiles: &[u32],
    ) -> Result<(), WgpuRenderError> {
        let field = self.fields.get_mut(&key).ok_or_else(|| unavailable(key))?;
        if field.written {
            return Err(WgpuRenderError::Validation(format!(
                "world field {key:?} already has a published write"
            )));
        }
        let generation = field.committed().map_or(Ok(1), |slot| {
            slot.generation
                .checked_add(1)
                .ok_or(WgpuRenderError::Capacity("world field generations"))
        })?;
        let pair = field
            .replacement
            .as_mut()
            .or(field.resident.as_mut())
            .ok_or_else(|| unavailable(key))?;
        let slot = &mut pair.slots[1 - pair.front];
        slot.generation = generation;
        let tiles = Arc::make_mut(&mut slot.dirty_tiles);
        tiles.clear();
        tiles.extend_from_slice(dirty_tiles);
        field.written = true;
        Ok(())
    }

    pub(in crate::gpu) fn output(
        &self,
        key: GraphResourceKey,
        updated: bool,
    ) -> Result<&FieldTextureBinding, WgpuRenderError> {
        let field = self.fields.get(&key).ok_or_else(|| unavailable(key))?;
        if updated {
            field
                .written
                .then(|| field.staging().map(FieldPair::back))
                .flatten()
        } else {
            field.committed()
        }
        .ok_or_else(|| unavailable(key))
    }

    pub(in crate::gpu) fn retain(
        &self,
        key: GraphResourceKey,
        updated: bool,
        retained: &mut Vec<Box<dyn Send + Sync>>,
    ) {
        if let Some(slot) = self.committed(key) {
            retained.push(Box::new(slot.lease.clone()));
        }
        if updated && let Ok(slot) = self.output(key, true) {
            retained.push(Box::new(slot.lease.clone()));
        }
    }

    pub(in crate::gpu) fn finish(&mut self, submission: Option<&GpuSubmission>) {
        for field in self.fields.values_mut() {
            let written = std::mem::take(&mut field.written);
            if written && let Some(ticket) = submission {
                if let Some(replacement) = field.replacement.take() {
                    field.resident = Some(replacement);
                }
                if let Some(pair) = &mut field.resident {
                    pair.front = 1 - pair.front;
                }
                field.in_flight.push_back(ticket.clone());
            } else {
                field.replacement = None;
            }
        }
        self.settle();
    }

    pub(in crate::gpu) fn settle(&mut self) {
        self.fields.retain(|_, field| {
            field.settle();
            field.resident.is_some() || !field.in_flight.is_empty() || field.replacement.is_some()
        });
    }
}

fn unavailable(key: GraphResourceKey) -> WgpuRenderError {
    WgpuRenderError::Validation(format!("world field {key:?} has no published version"))
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../../tests/unit/gpu/pass/fields.rs"]
mod tests;
