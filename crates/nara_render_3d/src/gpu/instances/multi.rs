use std::{collections::HashMap, sync::Arc};

use nara_asset::{
    Asset, AssetProductRef, AssetServer, AssetSlotRevision, Assets, Handle,
    model::{Material3dAsset, MeshAsset},
};
use nara_core::{Aabb3d, Affine3A};
use nara_render_data::MultiMesh3d;

use super::{
    CachedQuery, DrawRequest, DrawSource, Entity, EntityRef, GlobalTransform3d,
    InheritedVisibility, InstanceKey, InstanceTable, RenderLayers, Variant, World,
};

#[derive(Clone, Copy)]
pub(in crate::gpu) struct MultiDraw {
    pub(super) ordinal: usize,
    pub(super) local_bounds: Option<Aabb3d>,
    pub(super) receive_shadows: bool,
    pub(in crate::gpu) history: (usize, usize, u64),
}

type Query = (
    EntityRef<'static>,
    &'static MultiMesh3d,
    &'static GlobalTransform3d,
    &'static InheritedVisibility,
);

#[derive(Default)]
pub(super) struct MultiExtractor {
    query: CachedQuery<Query>,
    revisions: HashMap<Entity, (Affine3A, u64)>,
    meshes: Snapshots<MeshAsset>,
    materials: Snapshots<Material3dAsset>,
}

impl MultiExtractor {
    pub(super) fn extract(
        &mut self,
        world: &World,
        table: &mut InstanceTable,
    ) -> Result<(), &'static str> {
        self.revisions
            .retain(|entity, _| world.get::<MultiMesh3d>(*entity).is_some());
        let server = world.get_resource::<AssetServer>();
        let meshes = world.get_resource::<Assets<MeshAsset>>();
        let materials = world.get_resource::<Assets<Material3dAsset>>();
        for (entity, multi, transform, visibility) in self.query.iter(world) {
            let records = multi.visible_instances();
            if !visibility.get() || records.is_empty() {
                continue;
            }
            let Some(mesh) = self
                .meshes
                .resolve(meshes, server, multi.mesh, multi.mesh_source)
            else {
                continue;
            };
            let material =
                self.materials
                    .resolve(materials, server, multi.material, multi.material_source);
            let layers = entity
                .get::<RenderLayers>()
                .copied()
                .unwrap_or(RenderLayers(multi.layers));
            let parent = transform.affine();
            let dirty = self
                .revisions
                .insert(entity.id(), (parent, multi.instances.revision()))
                .filter(|&(old_parent, _)| old_parent == parent)
                .map_or(0..records.len(), |(_, revision)| {
                    multi.instances.dirty_range_since(revision)
                });
            let history = (
                multi.instances.as_slice().len(),
                records.len(),
                multi.motion_revision(),
            );
            for (ordinal, record) in records.iter().enumerate() {
                let key = InstanceKey(entity.id(), Variant::Authored, Some(ordinal));
                let cached = table.slots.get(&key).filter(|_| !dirty.contains(&ordinal));
                let transform = cached.map_or_else(
                    || parent * record.transform,
                    |&slot| table.draws[slot].transform,
                );
                table.extract_draw(
                    world,
                    DrawSource {
                        entity,
                        mesh,
                        transform,
                        layers,
                        request: DrawRequest {
                            shadow: multi.cast_shadows,
                            ..DrawRequest::AUTHORED
                        },
                        lod_group: false,
                        override_material: material,
                        multi: Some((
                            MultiDraw {
                                ordinal,
                                local_bounds: record.bounds,
                                receive_shadows: multi.receive_shadows,
                                history,
                            },
                            record,
                        )),
                    },
                )?;
            }
        }
        self.meshes.prune();
        self.materials.prune();
        Ok(())
    }
}

struct Snapshots<T: Asset>(HashMap<Handle<T>, (AssetSlotRevision, Arc<T>)>);

impl<T: Asset> Default for Snapshots<T> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<T: Asset + Clone> Snapshots<T> {
    fn resolve(
        &mut self,
        assets: Option<&Assets<T>>,
        server: Option<&AssetServer>,
        handle: Option<Handle<T>>,
        source: Option<AssetProductRef>,
    ) -> Option<&Arc<T>> {
        let assets = assets?;
        let handle = handle.or_else(|| server?.get_product_handle(source?))?;
        let value = assets.get(handle)?;
        let revision = assets.slot_revision(handle);
        let entry = self
            .0
            .entry(handle)
            .or_insert_with(|| (revision.clone(), Arc::new(value.clone())));
        if entry.0 != revision {
            *entry = (revision, Arc::new(value.clone()));
        }
        Some(&entry.1)
    }

    fn prune(&mut self) {
        self.0.retain(|_, (_, asset)| Arc::strong_count(asset) > 1);
    }
}
