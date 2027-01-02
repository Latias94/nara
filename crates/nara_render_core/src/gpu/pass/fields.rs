use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use nara_ecs::bevy_ecs::world::WorldId;

use crate::gpu::{
    GpuContext, GpuEpoch, GpuSubmission, GpuWorkStatus, GraphResourceKey, GraphTexture,
    PooledTextureDescriptor, TextureCache, TextureLease, WgpuNativeWorkStats, WgpuRenderError,
};

const SAFETY_MAX_FIELD_PAIRS: usize = 512;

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
        while let Some(ticket) = self
            .in_flight
            .pop_front_if(|t| t.status() != GpuWorkStatus::Pending)
        {
            if ticket.status() != GpuWorkStatus::Complete {
                self.resident = None;
                self.replacement = None;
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
        let textures = TextureCache::with_max_active(2 * SAFETY_MAX_FIELD_PAIRS);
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
        committed_only: impl Iterator<Item = GraphResourceKey>,
    ) -> Result<u64, WgpuRenderError> {
        self.settle();
        let switching = self.scope != Some((world, epoch));
        let mut read_bytes = 0u64;
        for key in committed_only {
            let slot = self
                .committed(key)
                .filter(|_| !switching)
                .ok_or_else(|| unavailable(key))?;
            read_bytes = read_bytes.saturating_add(slot.lease.descriptor().backing_bytes(false));
        }
        if self.scope.is_some_and(|(_, old)| old != epoch) {
            return Self::default().reserve_updates(updates);
        }
        self.check_space(updates, |key, field| {
            switching || key.is_scoped() && !active(key) && field.in_flight.is_empty()
        })
        .map(|bytes| bytes.saturating_add(read_bytes))
    }

    pub(in crate::gpu) fn reserve_updates(
        &self,
        updates: impl Iterator<Item = (GraphResourceKey, PooledTextureDescriptor)>,
    ) -> Result<u64, WgpuRenderError> {
        self.check_space(updates, |_, _| false)
    }

    fn check_space(
        &self,
        updates: impl Iterator<Item = (GraphResourceKey, PooledTextureDescriptor)>,
        prune: impl Fn(GraphResourceKey, &Field) -> bool,
    ) -> Result<u64, WgpuRenderError> {
        let mut resident = 0;
        let mut prunable = 0;
        for (&key, field) in &self.fields {
            if prune(key, field) {
                // Read-only submissions may retain just the published half of a pair.
                prunable += field
                    .resident
                    .iter()
                    .chain(&field.replacement)
                    .flat_map(|pair| &pair.slots)
                    .filter(|slot| Arc::strong_count(&slot.lease) == 1)
                    .count();
            } else {
                resident += usize::from(field.resident.is_some());
            }
        }
        let mut bytes = 0u64;
        // Updating reads the front and writes the back, even when the pair is resident.
        let replacements = updates
            .inspect(|(_, desc)| {
                bytes = bytes.saturating_add(desc.backing_bytes(false).saturating_mul(2));
            })
            .filter(|&(key, desc)| {
                self.fields
                    .get(&key)
                    .filter(|f| !prune(key, f))
                    .and_then(Field::committed)
                    .is_none_or(|slot| slot.lease.descriptor() != desc.normalized())
            })
            .count();
        if resident + replacements > SAFETY_MAX_FIELD_PAIRS {
            return Err(WgpuRenderError::Capacity("world field texture pairs"));
        }
        self.textures
            .check_available((2 * replacements).saturating_sub(prunable))?;
        Ok(bytes)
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
