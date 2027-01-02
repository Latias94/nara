use std::{
    collections::{BTreeSet, HashMap, HashSet},
    ops::Range,
    sync::Arc,
};

use bytemuck::{Pod, Zeroable};
use nara_animation::MeshSkin3d;
use nara_asset::{
    Asset, AssetServer, AssetSlotRevision, AssetSnapshots, AssetStates, Assets,
    model::{AlphaMode, Material3dAsset, MeshAsset, MeshTopology, ShadingModel3d},
};
use nara_core::{Aabb3d, Affine3A, Color, Mat4, Vec3, Vec4};
use nara_ecs::{
    CachedQuery, Entity, Ref, World,
    bevy_ecs::{
        change_detection::{MAX_CHANGE_AGE, Tick},
        world::{EntityRef, WorldId},
    },
};
use nara_pbr_shader::PsoAlphaMode;
use nara_render_core::{RenderViewId, gpu::mesh_asset::MeshKey};
use nara_render_data::{CameraPresentationPoses, RenderLayers};
use nara_render_data_3d::{
    DetailLayer3d, LodGroup3d, MaterialInstanceData3d, Mesh3d, MultiMesh3dInstance,
    NotDecalReceiver, NotShadowCaster, NotShadowReceiver, Outline3d, ShadowMobility3d, SkinnedMesh,
    StandardMaterial,
    model_scene::ModelMorphWeights,
    skinning::{SkinWinding, skin_joint_range, skinned_bounds},
};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, MorphWeights3d};

use crate::material::{LiveMaterialSnapshots, MaterialLayoutTier, ShaderMaterial3d};

use super::{
    lod::{DrawRequest, LodFrame, LodViews, Variant},
    morph::MorphFrame,
};

mod deformation;
mod draw;
mod host;
use draw::world_bounds;
pub(super) use draw::{
    Draw, ShadowMobilityClass, caster_geometry, coverage_alpha, pad_vertex_bounds,
    screen_outline_bounds,
};
mod material_key;
mod pod;
use deformation::{Deformation, has_deformation};
use material_key::DescriptorShaders;
pub(super) use material_key::{MaterialId, MaterialVariantKey};
pub(super) use pod::{DrawAppearance, DrawData, pack_outline_color};
use pod::{
    NO_DECAL_RECEIVER, NO_SHADOW_RECEIVER, REFLECTED_SKIN, REFLECTED_TRANSFORM, USES_SCENE_COLOR,
};
mod lightmap;
mod materials;
mod multi;
mod occlusion;
mod skinned_multi;
mod static_meshes;

pub(super) use lightmap::DrawLightmap;
use lightmap::draw_lightmap;
pub(super) use lightmap::has_lightmaps;
use materials::MaterialInputs;
pub(super) use materials::{
    MToonMaterial, Material, MaterialBindingKey, MaterialRoute, MaterialTable,
};
pub(super) use multi::MultiDraw;
use multi::{MultiExtractor, MultiSource};

#[cfg(test)]
#[path = "../../tests/unit/extract/gpu/instances/tests.rs"]
mod tests;

type LodQuery = (
    EntityRef<'static>,
    Ref<'static, LodGroup3d>,
    &'static GlobalTransform,
    &'static InheritedVisibility,
);

/// Work in the latest instance extraction. Slot and bounds counts cover MultiMesh3d
/// hosts. Bytes count actual writes to the two shared buffers, including ordinary draws,
/// coalesced gaps, and full uploads after a resize or world change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MultiMesh3dUpdateMetrics {
    pub visited_bounds: usize,
    pub rebuilt_chunks: usize,
    pub geometry_slots: usize,
    pub appearance_only_slots: usize,
    pub appearance_upload_bytes: usize,
    pub draw_upload_bytes: usize,
    /// CPU writes of previous poses, joint palettes and morph weights across all motion views.
    /// Excludes camera uniforms, padding, empty bindings and GPU copies.
    pub motion_upload_bytes: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct InstanceKey(Entity, Variant, Option<usize>);

#[derive(Default)]
struct PrecomputedRigid {
    data: Option<DrawData>,
    bounds: (Option<Aabb3d>, Vec3),
}

struct DrawSource<'a> {
    entity: EntityRef<'a>,
    mesh: &'a Arc<MeshAsset>,
    transform: Affine3A,
    layers: RenderLayers,
    request: DrawRequest,
    lod_group: bool,
    override_material: Option<&'a Arc<Material3dAsset>>,
    multi: Option<MultiSource<'a>>,
}

#[derive(PartialEq)]
struct Host {
    material_id: MaterialId,
    material: materials::MaterialKey,
    has_custom_shader: bool,
    live_targets: bool,
    animated_mtoon_uv: bool,
    detail_tier: MaterialLayoutTier,
    route: MaterialRoute,
    lightmap: Option<DrawLightmap>,
    unresolved_lightmap: bool,
    teleport_generation: u64,
    no_shadow_caster: bool,
    shadow_mobility: Option<ShadowMobility3d>,
    no_shadow_receiver: bool,
    no_decal_receiver: bool,
}

fn store_revision<T: Asset>(world: &World) -> Option<AssetSlotRevision> {
    world
        .get_resource::<Assets<T>>()
        .map(Assets::store_revision)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct LightmapTableEpoch(pub(super) u64);

impl Default for LightmapTableEpoch {
    fn default() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Default)]
pub(super) struct InstanceTable {
    stamp: Option<(WorldId, Tick)>,
    synced: bool,
    meshes: static_meshes::StaticMeshes,
    // The live prefix is rewritten in place. Unchanged hosts advance this cursor only.
    live: usize,
    #[cfg(test)]
    extracted: usize,
    #[cfg(test)]
    precomputed: usize,
    #[cfg(test)]
    pub(super) mesh_calls: usize,
    catalog: [bool; 2],
    multi: MultiExtractor,
    lod_groups: CachedQuery<LodQuery>,
    slots: HashMap<InstanceKey, usize>,
    pub(super) lods: LodFrame,
    occlusion: occlusion::FadeSlots,
    pub(super) draws: Vec<Draw>,
    pub(super) data: Vec<DrawData>,
    pub(super) appearances: Vec<DrawAppearance>,
    pub(super) dirty_appearances: Vec<usize>,
    pub(super) order: Vec<usize>,
    pub(super) dirty: BTreeSet<usize>,
    pub(super) lightmap_epoch: LightmapTableEpoch,
    pub(super) lightmap_slots: HashSet<usize>,
    pub(super) dirty_lightmaps: BTreeSet<usize>,
    pub(super) caster_revision: u64,
    pub(super) static_caster_revision: u64,
    pub(super) caster_topology_revision: u64,
    pub(super) dynamic_caster_hosts: Vec<usize>,
    pub(super) anchored_caster_hosts: Vec<usize>,
    caster_topology_changed: bool,
    caster_changed: bool,
    static_caster_changed: bool,
    pub(super) pose_revisions: Vec<u64>,
    pub(super) materials: MaterialTable,
    pub(super) live_materials: LiveMaterialSnapshots,
    descriptor_shaders: DescriptorShaders,
    pub(super) last_good: HashMap<MaterialId, ShaderMaterial3d>,
    pub(super) joints: skinned_multi::JointStream,
    mesh_snapshots: AssetSnapshots<MeshAsset>,
    material_snapshots: AssetSnapshots<Material3dAsset>,
    pub(super) morph: MorphFrame,
    material_edits: Vec<(usize, Option<Arc<Material3dAsset>>)>,
    deformed_meshes: HashSet<MeshKey>,
    skin_palette: Vec<Mat4>,
    skin_model_scratch: Vec<Affine3A>,
    skin_joint_ranges: HashMap<MeshKey, Range<usize>>,
    pub(super) capacity_error: Option<&'static str>,
}

impl InstanceTable {
    /// Filter an extraction-ordered stream without hashing individual instances.
    pub(super) fn host_variants(
        &self,
        indices: impl Iterator<Item = usize>,
    ) -> impl Iterator<Item = usize> {
        let mut host = None;
        let mut seen = 0u8;
        indices.filter(move |&index| {
            let draw = &self.draws[index];
            if draw.multi.is_none() {
                return true;
            }
            if host != Some(draw.entity) {
                host = Some(draw.entity);
                seen = 0;
            }
            let mask = 1 << draw.winding_variant();
            let new = seen & mask == 0;
            seen |= mask;
            new
        })
    }

    pub(super) fn set_outline_colors(&mut self, outlines: &HashMap<Entity, Outline3d>) -> bool {
        let mut found = false;
        let mut order = self.order.as_slice();
        while let Some(&slot) = order.first() {
            let draw = &self.draws[slot];
            let (slots, rest) = order.split_at(self.host_len(draw));
            order = rest;
            if let Some(outline) = outlines.get(&draw.entity) {
                found = true;
                let packed = outline.color.map_or(1, pack_outline_color);
                for &slot in slots {
                    if self.data[slot].outline_color != packed {
                        self.data[slot].outline_color = packed;
                        self.dirty.insert(slot);
                    }
                }
            }
        }
        for slot in self.order.len()..self.draws.len() {
            let source = self.order[self.draws[slot].order];
            let color = self.data[source].outline_color;
            if self.data[slot].outline_color != color {
                self.data[slot].outline_color = color;
                self.dirty.insert(slot);
            }
        }
        found
    }

    pub(super) fn set_xray_params(
        &mut self,
        xrays: &HashMap<Entity, nara_render_data_3d::OccludedSilhouette3d>,
    ) -> bool {
        let mut found = false;
        let mut order = self.order.as_slice();
        while let Some(&slot) = order.first() {
            let draw = &self.draws[slot];
            let (slots, rest) = order.split_at(self.host_len(draw));
            order = rest;
            if let Some(&silhouette) = xrays.get(&draw.entity)
                && silhouette.is_active()
            {
                found = true;
                let packed = pod::pack_xray_params(silhouette);
                for &slot in slots {
                    if self.data[slot].xray_params != packed {
                        self.data[slot].xray_params = packed;
                        self.dirty.insert(slot);
                    }
                }
            }
        }
        for slot in self.order.len()..self.draws.len() {
            let source = self.order[self.draws[slot].order];
            let params = self.data[source].xray_params;
            if self.data[slot].xray_params != params {
                self.data[slot].xray_params = params;
                self.dirty.insert(slot);
            }
        }
        found
    }

    /// Returns a copy of the latest instance work counters.
    #[must_use]
    pub(super) fn metrics_snapshot(&self) -> MultiMesh3dUpdateMetrics {
        self.multi.work
    }

    pub(super) fn metrics(&mut self) -> &mut MultiMesh3dUpdateMetrics {
        &mut self.multi.work
    }

    fn update_appearance(&mut self, slot: usize, appearance: DrawAppearance) -> bool {
        if self.appearances[slot] == appearance {
            return false;
        }
        self.appearances[slot] = appearance;
        self.dirty_appearances.push(slot);
        true
    }

    pub(super) fn begin_extraction(&mut self) {
        self.synced = false;
    }

    pub(super) fn has_deformed_meshes(&self) -> bool {
        !self.deformed_meshes.is_empty()
    }

    pub(super) fn world(&self) -> Option<WorldId> {
        self.stamp.map(|(world, _)| world)
    }

    pub(super) fn take_history(&mut self) -> Self {
        Self {
            stamp: self.stamp,
            lods: self.lods.take_history(),
            materials: self.materials.take_history(),
            ..Self::default()
        }
    }

    pub(super) fn shows(
        &self,
        target: nara_render_core::RenderTarget,
        view: RenderViewId,
        draw: &Draw,
    ) -> bool {
        !draw.lod_group || self.lods.shows(target, view, draw.entity, draw.variant)
    }

    pub(super) fn shows_probe(&self, probe: Entity, draw: &Draw) -> bool {
        !draw.lod_group || self.lods.shows_probe(probe, draw.entity, draw.variant)
    }

    #[cfg(test)]
    pub(super) fn sync(&mut self, world: &World, views: &LodViews) -> bool {
        self.sync_with_inheritance(world, views, |_| None)
    }

    pub(super) fn sync_with_inheritance(
        &mut self,
        world: &World,
        views: &LodViews,
        parent: impl Fn(Entity) -> Option<(RenderViewId, Entity)>,
    ) -> bool {
        nara_app::profile_scope!("nara.render3d.instances_extract");
        let now = world.read_change_tick();
        let stamp = (world.id(), now);
        if self.synced && self.stamp == Some(stamp) {
            return false;
        }
        if self.world() != Some(stamp.0) {
            *self = Self::default();
        }
        let since = self.stamp.replace(stamp).map(|(_, tick)| tick);
        // Extraction mutates the instance table while iterating the retained query.
        let mut meshes = std::mem::take(&mut self.meshes);
        let mut lod_groups = std::mem::take(&mut self.lod_groups);
        self.clear_fade_slots();
        let result = self
            .extract(world, since, &mut meshes, &mut lod_groups, views)
            .and_then(|()| self.extract_fades(world, views, parent));
        if result.is_err() || self.draws.is_empty() {
            let lods = if result.is_ok() {
                std::mem::take(&mut self.lods)
            } else {
                self.lods.take_history()
            };
            *self = Self {
                stamp: Some(stamp),
                lods,
                capacity_error: result.err(),
                materials: self.materials.take_history(),
                ..Self::default()
            };
        } else {
            self.capacity_error = None;
            self.meshes = meshes;
        }
        self.lod_groups = lod_groups;
        self.synced = true;
        true
    }

    fn extract(
        &mut self,
        world: &World,
        since: Option<Tick>,
        meshes: &mut static_meshes::StaticMeshes,
        lod_groups: &mut CachedQuery<LodQuery>,
        views: &LodViews,
    ) -> Result<(), &'static str> {
        self.live = 0;
        #[cfg(test)]
        {
            self.extracted = 0;
            self.precomputed = 0;
            self.mesh_calls = 0;
        }
        self.material_edits.clear();
        self.joints.begin();
        self.morph.clear();
        self.deformed_meshes.clear();
        self.live_materials.begin();
        self.descriptor_shaders.retry = !self.descriptor_shaders.blocked.is_empty();
        self.descriptor_shaders.blocked.clear();
        self.descriptor_shaders
            .cache
            .retain(|_, (asset, _, _)| asset.strong_count() > 0);
        let now = world.read_change_tick();
        let since = since.filter(|t| {
            now.get()
                .checked_sub(t.get())
                .is_some_and(|age| age < MAX_CHANGE_AGE)
        });
        // Catalogue ticks only prompt a resolution check. Idle load systems borrow the server mutably.
        let ticks = [
            world.get_resource_change_ticks::<AssetServer>(),
            world.get_resource_change_ticks::<AssetStates>(),
        ];
        let present = ticks.each_ref().map(Option::is_some);
        let touched = |t: Tick| since.is_none_or(|s| s == t || t.is_newer_than(s, now));
        let inspect = since.is_none()
            || present != self.catalog
            || ticks.into_iter().flatten().any(|t| touched(t.changed));
        self.catalog = present;
        self.caster_changed = self.materials.refresh_images(
            world,
            inspect,
            &self.draws,
            self.multi.lod_shadow_materials(),
        );
        self.static_caster_changed = self.caster_changed;
        self.caster_topology_changed = self.caster_changed;
        meshes.extract(world, since, inspect, self)?;
        let mut lods = std::mem::take(&mut self.lods);
        lods.begin();
        let lod_result: Result<(), &'static str> = (|| {
            for (entity, group, transform, visibility) in lod_groups.iter(world) {
                if !visibility.get() {
                    continue;
                }
                let layers = entity.get::<RenderLayers>().copied().unwrap_or_default();
                let authored = entity
                    .get::<Mesh3d>()
                    .and_then(|mesh| self.mesh_snapshots.resolve(world, &mesh.0));
                lods.prepare_group(world, views, entity, group, transform, layers);
                for &request in lods.requests() {
                    let selected = lods.draw(request.variant);
                    if let Some(mesh) = selected.map(|draw| &draw.mesh).or(authored.as_ref()) {
                        self.commit_draw(
                            world,
                            DrawSource {
                                entity,
                                mesh,
                                transform: crate::gpu::presentation_pose(
                                    world,
                                    entity.id(),
                                    transform,
                                ),
                                layers,
                                request,
                                lod_group: true,
                                override_material: selected.and_then(|draw| draw.material.as_ref()),
                                multi: None,
                            },
                            None,
                        )?;
                    }
                }
            }
            Ok(())
        })();
        lods.finish_prepare();
        self.lods = lods;
        lod_result?;

        let mut multi = std::mem::take(&mut self.multi);
        let result = multi.extract(world, self);
        self.multi = multi;
        result?;

        self.order.truncate(self.live);
        // Every live key occurs once. Only a missing key can require the compaction scan.
        if self.live != self.draws.len() {
            for slot in (0..self.draws.len()).rev() {
                if self.order.get(self.draws[slot].order) != Some(&slot) {
                    self.remove(slot);
                }
            }
        }
        // Extraction order is usually dense. Keep the allocation across frames and
        // canonicalize pending writes after swap removal and any skipped submissions.
        self.dirty_appearances
            .retain(|&slot| slot < self.draws.len());
        self.dirty_appearances.sort_unstable();
        self.dirty_appearances.dedup();
        if self.caster_changed {
            use std::sync::atomic::{AtomicU64, Ordering};
            static REVISION: AtomicU64 = AtomicU64::new(1);
            self.caster_revision = REVISION.fetch_add(1, Ordering::Relaxed);
        }
        if self.static_caster_changed {
            use std::sync::atomic::{AtomicU64, Ordering};
            static STATIC_REVISION: AtomicU64 = AtomicU64::new(1);
            self.static_caster_revision = STATIC_REVISION.fetch_add(1, Ordering::Relaxed);
        }
        self.finish_materials(world)?;
        if self.caster_topology_changed || self.static_caster_changed {
            use std::sync::atomic::{AtomicU64, Ordering};
            static TOPOLOGY: AtomicU64 = AtomicU64::new(1);
            if self.caster_topology_changed {
                self.caster_topology_revision = TOPOLOGY.fetch_add(1, Ordering::Relaxed);
            }
            let mut dynamic = std::mem::take(&mut self.dynamic_caster_hosts);
            let mut anchored = std::mem::take(&mut self.anchored_caster_hosts);
            dynamic.clear();
            anchored.clear();
            for (draw, slots) in self.host_spans() {
                if self.casts_shadow(draw) {
                    match self.shadow_mobility_class(draw) {
                        ShadowMobilityClass::Dynamic => dynamic.push(slots[0]),
                        ShadowMobilityClass::Anchored(_) => anchored.push(slots[0]),
                        ShadowMobilityClass::Static => {}
                    }
                }
            }
            self.dynamic_caster_hosts = dynamic;
            self.anchored_caster_hosts = anchored;
        }
        self.mesh_snapshots.prune();
        self.material_snapshots.prune();
        self.live_materials.finish();
        self.skin_joint_ranges
            .retain(|mesh, _| self.deformed_meshes.contains(mesh));
        self.morph.finish(&mut self.data, &mut self.dirty)?;
        Ok(())
    }

    fn mark_live(&mut self, slot: usize) {
        if self.live < self.order.len() {
            self.order[self.live] = slot;
        } else {
            self.order.push(slot);
        }
        self.live += 1;
    }

    fn commit_draw(
        &mut self,
        world: &World,
        source: DrawSource<'_>,
        rigid: Option<&PrecomputedRigid>,
    ) -> Result<(), &'static str> {
        const CAPACITY: &str = "3D draw buffer";
        let DrawSource {
            entity,
            mesh,
            transform,
            layers,
            request,
            lod_group,
            override_material,
            multi,
        } = source;
        #[cfg(test)]
        {
            self.extracted += 1;
            self.precomputed += usize::from(rigid.is_some());
        }
        let resolved;
        let (host, base) = if let Some(instance) = multi {
            (instance.host, override_material)
        } else {
            resolved = self.resolve_host(
                world,
                entity,
                override_material,
                (request.variant, false),
                request.shadow,
                true,
            );
            (&resolved.0, resolved.1.as_ref())
        };
        let Host {
            route,
            unresolved_lightmap,
            teleport_generation,
            no_shadow_caster,
            shadow_mobility,
            no_shadow_receiver,
            no_decal_receiver,
            ..
        } = *host;
        let lightmap = host.lightmap.clone();
        let appearance = multi.map_or_else(
            || {
                DrawAppearance::new(
                    entity
                        .get::<MaterialInstanceData3d>()
                        .map_or(Vec4::ZERO, |data| data.0),
                    Vec4::ONE,
                )
            },
            |source| DrawAppearance::new(source.record.custom, source.record.color),
        );
        let shared_deformation = multi.and_then(|source| source.deformation);
        let deformed = multi.map_or_else(
            || rigid.is_none() && has_deformation(mesh),
            |_| shared_deformation.is_some(),
        );
        let translation_low = multi.map_or(Vec3::ZERO, |source| source.translation_low);
        let multi = multi.map(|source| source.draw);
        let ordinal = multi.map(|instance| instance.ordinal);
        let local_bounds = multi.and_then(|instance| instance.local_bounds);
        let key = InstanceKey(entity.id(), request.variant, ordinal);
        let slot = self.slots.get(&key).copied();
        let previous = slot.map(|slot| &self.draws[slot]);
        let transform_changed = previous.is_none_or(|draw| draw.transform != transform)
            || slot.is_some_and(|slot| self.data[slot].translation_low() != translation_low);
        let mesh_changed = previous.is_none_or(|draw| !Arc::ptr_eq(&draw.mesh.0, mesh));
        let geometry_changed = transform_changed
            || mesh_changed
            || previous.and_then(|draw| draw.multi.and_then(|instance| instance.local_bounds))
                != local_bounds;
        let material_changed =
            previous.is_none_or(|draw| host.material != self.materials.get(draw.material).key);
        let mobility_changed = previous.is_some_and(|draw| draw.shadow_mobility != shadow_mobility);
        let was_static = previous.is_some_and(|old| self.is_static_shadow_caster(old));
        let becomes_static = self.is_static_candidate(
            host,
            mesh,
            base,
            request.fade != 0.0,
            lod_group,
            multi.is_some_and(|m| m.skinned),
        );
        let draw_caster_edited = previous.is_none_or(|old| {
            old.no_shadow_caster != no_shadow_caster
                || mobility_changed
                || (!no_shadow_caster
                    && (transform_changed
                        || mesh_changed
                        || material_changed
                        || (host.has_custom_shader
                            && slot.is_some_and(|i| self.appearances[i] != appearance))
                        || old.layers != layers
                        || old.route != route
                        || old.teleport_generation != teleport_generation))
        });
        // MultiMesh compares the final world bounds after extraction. A different
        // local bound can round to the same world box.
        self.caster_topology_changed |= mesh_changed
            || material_changed
            || mobility_changed
            || previous.is_none_or(|old| {
                old.no_shadow_caster != no_shadow_caster
                    || old.layers != layers
                    || old.route != route
                    || old.dithered != (request.fade != 0.)
                    || old.lod_group != lod_group
                    || old.multi.is_some_and(|m| m.skinned) != multi.is_some_and(|m| m.skinned)
            });
        self.caster_changed |= draw_caster_edited;
        // Explicit mobility edits invalidate even when automatic eligibility agrees.
        self.static_caster_changed |= mobility_changed
            || (was_static != becomes_static)
            || ((was_static || becomes_static) && draw_caster_edited);
        if self.live == self.order.len() {
            self.order.try_reserve(1).map_err(|_| CAPACITY)?;
        }
        let previous_data = slot.map(|slot| self.data[slot]);
        let data = if !transform_changed {
            previous_data
        } else if let Some(rigid) = rigid {
            // A singular precomputed transform must skip the draw, just like the inline path.
            rigid.data
        } else {
            DrawData::from_transform(transform, translation_low)
        };
        let Some(mut data) = data else { return Ok(()) };
        if host.material.detail.is_none()
            && let Some(layer) = entity.get::<DetailLayer3d>()
        {
            self.materials.report_detail(layer, host.detail_tier);
        }
        let order = self.live;
        let fade = request.fade.to_bits();
        let receiver_flags = (u32::from(no_decal_receiver) * NO_DECAL_RECEIVER)
            | (u32::from(no_shadow_receiver) * NO_SHADOW_RECEIVER);
        if let Some(slot) = slot
            && self.draws[slot].route == route
            && !geometry_changed
            && !deformed
            && !material_changed
        {
            let draw = &mut self.draws[slot];
            draw.teleport_generation = teleport_generation;
            draw.order = order;
            draw.lod_group = lod_group;
            draw.dithered = request.fade != 0.0;
            draw.layers = layers;
            draw.no_shadow_caster = no_shadow_caster;
            draw.shadow_mobility = shadow_mobility;
            draw.no_decal_receiver = no_decal_receiver;
            if draw.lightmap != lightmap {
                if lightmap.is_some() {
                    self.lightmap_slots.insert(slot);
                } else {
                    self.lightmap_slots.remove(&slot);
                }
                self.dirty_lightmaps.insert(slot);
            }
            draw.lightmap = lightmap;
            draw.unresolved_lightmap = unresolved_lightmap;
            draw.multi = multi;
            let data = &mut self.data[slot];
            let flags = (data.flags & !(NO_SHADOW_RECEIVER | NO_DECAL_RECEIVER)) | receiver_flags;
            if (data.flags, data.morph[3]) != (flags, fade) {
                (data.flags, data.morph[3]) = (flags, fade);
                self.dirty.insert(slot);
            }
            self.update_appearance(slot, appearance);
            self.mark_live(slot);
            return Ok(());
        }

        if let Some(previous) = previous_data {
            data.surface_index = previous.surface_index;
            data.lightmap_uv_rect = previous.lightmap_uv_rect;
            data.lightmap_meta = previous.lightmap_meta;
            data.shadowmask_lights = previous.shadowmask_lights;
            data.outline_color = previous.outline_color;
            data.xray_params = previous.xray_params;
        }
        let mesh = MeshKey(Arc::clone(mesh));
        let (local_bounds, uncertain_winding) = if deformed {
            let authored_pose;
            let pose = match shared_deformation {
                Some(pose) => pose,
                None => {
                    authored_pose = self.prepare_deformation(world, entity, &mesh, transform)?;
                    &authored_pose
                }
            };
            data.skin_offset = pose.skin_offset;
            data.skin_count = pose.skin_count;
            data.flags = (data.flags & REFLECTED_TRANSFORM)
                | (u32::from(matches!(pose.winding, SkinWinding::UniformReflection(_)))
                    * REFLECTED_SKIN);
            data.morph = pose.morph;
            let bounds = if multi.is_some() {
                local_bounds
            } else {
                pose.bounds
            };
            (bounds, pose.winding == SkinWinding::Uncertain)
        } else {
            data.skin_offset = 0;
            data.skin_count = 0;
            data.morph = [0; 4];
            data.flags &= REFLECTED_TRANSFORM;
            (Some(local_bounds.unwrap_or_else(|| mesh.0.bounds())), false)
        };
        let (bounds, center) = rigid.map_or_else(
            || world_bounds(local_bounds, transform, translation_low),
            |rigid| rigid.bounds,
        );
        let bounds = bounds.and_then(|bounds| pad_vertex_bounds(bounds, route.padding));
        let (material, double_sided) = if material_changed {
            if let Some(slot) = slot {
                self.materials.release(self.draws[slot].material);
            }
            self.material_edits.try_reserve(1).map_err(|_| CAPACITY)?;
            self.material_edits.push((order, base.cloned()));
            (0, false)
        } else {
            let material = self.draws[slot.expect("retained material")].material;
            (material, self.materials.get(material).double_sided)
        };
        data.morph[3] = fade;
        let reflected =
            (data.flags & REFLECTED_TRANSFORM != 0) ^ (data.flags & REFLECTED_SKIN != 0);
        // Variant is part of the slot key. Keep the last resolved material bit until
        // finish_materials replaces it, even if compaction reuses the surface index.
        data.flags |= receiver_flags
            | (u32::from(route.scene_color) * USES_SCENE_COLOR)
            | DrawData::lod_flags(request.variant)
            | previous_data.map_or(0, |old| old.flags & pod::DRAW_IS_IMPOSTOR);
        let draw = Draw {
            material_id: host.material_id.clone(),
            entity: entity.id(),
            teleport_generation,
            variant: request.variant,
            lod_group,
            dithered: request.fade != 0.0,
            order,
            mesh,
            material,
            bounds,
            center,
            reflected,
            double_sided: double_sided || uncertain_winding,
            route,
            layers,
            no_shadow_caster,
            shadow_mobility,
            no_decal_receiver,
            transform,
            lightmap,
            unresolved_lightmap,
            multi,
            uncertain_winding,
        };
        let slot = if let Some(slot) = slot {
            let old = &self.draws[slot];
            let lightmap_changed = old.lightmap != draw.lightmap;
            self.caster_topology_changed |= old.reflected != draw.reflected
                || old.double_sided != draw.double_sided
                || old.bounds.is_some() != draw.bounds.is_some();
            self.caster_changed |= old.bounds != draw.bounds && !draw.no_shadow_caster;
            self.draws[slot] = draw;
            if lightmap_changed {
                if self.draws[slot].lightmap.is_some() {
                    self.lightmap_slots.insert(slot);
                } else {
                    self.lightmap_slots.remove(&slot);
                }
                self.dirty_lightmaps.insert(slot);
            }
            self.update_appearance(slot, appearance);
            if bytemuck::bytes_of(&self.data[slot]) != bytemuck::bytes_of(&data) {
                self.data[slot] = data;
                self.dirty.insert(slot);
            }
            slot
        } else {
            self.draws.try_reserve(1).map_err(|_| CAPACITY)?;
            self.appearances.try_reserve(1).map_err(|_| CAPACITY)?;
            self.data.try_reserve(1).map_err(|_| CAPACITY)?;
            self.slots.try_reserve(1).map_err(|_| CAPACITY)?;
            let slot = self.draws.len();
            let has_lightmap = draw.lightmap.is_some();
            self.slots.insert(key, slot);
            self.draws.push(draw);
            self.data.push(data);
            self.appearances.push(appearance);
            self.dirty_appearances.push(slot);
            self.dirty.insert(slot);
            if has_lightmap {
                self.lightmap_slots.insert(slot);
                self.dirty_lightmaps.insert(slot);
            }
            slot
        };
        self.mark_live(slot);
        Ok(())
    }

    fn update_surface_index(&mut self, slot: usize) -> Result<(), &'static str> {
        let index = u32::try_from(self.draws[slot].material).map_err(|_| "3D surface buffer")?;
        if self.data[slot].surface_index != index {
            self.data[slot].surface_index = index;
            self.dirty.insert(slot);
        }
        Ok(())
    }

    fn remove(&mut self, slot: usize) {
        let was_static = self.is_static_shadow_caster(&self.draws[slot]);
        self.caster_topology_changed = true;
        let removed = self.draws.swap_remove(slot);
        let removed_data = self.data.swap_remove(slot);
        let removed_appearance = self.appearances.swap_remove(slot);
        self.caster_changed |= !removed.no_shadow_caster;
        self.static_caster_changed |= was_static;
        self.slots.remove(&removed.key());
        self.materials.release(removed.material);
        let last = self.draws.len();
        self.dirty.remove(&last);
        self.lightmap_slots.remove(&slot);
        self.dirty_lightmaps.remove(&slot);
        if self.lightmap_slots.remove(&last) {
            self.lightmap_slots.insert(slot);
        }
        if self.dirty_lightmaps.remove(&last) {
            self.dirty_lightmaps.insert(slot);
        }
        if let Some(swapped) = self.draws.get(slot) {
            self.slots.insert(swapped.key(), slot);
            self.order[swapped.order] = slot;
            if let Some(host) = self.multi.hosts.get_mut(&swapped.entity) {
                host.dense = None;
            }
            if removed_appearance != self.appearances[slot] {
                self.dirty_appearances.push(slot);
            }
            if bytemuck::bytes_of(&removed_data) != bytemuck::bytes_of(&self.data[slot]) {
                self.dirty.insert(slot);
            }
        }
    }
}
