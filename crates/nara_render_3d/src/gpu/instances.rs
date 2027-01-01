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

#[derive(Clone)]
pub(super) struct Draw {
    pub(super) entity: Entity,
    pub(super) material_id: MaterialId,
    pub(super) teleport_generation: u64,
    variant: Variant,
    pub(super) lod_group: bool,
    pub(super) dithered: bool,
    pub(super) order: usize,
    pub(super) mesh: MeshKey,
    pub(super) material: usize,
    pub(super) bounds: Option<Aabb3d>,
    pub(super) center: Vec3,
    pub(super) reflected: bool,
    pub(super) double_sided: bool,
    pub(super) route: MaterialRoute,
    pub(super) layers: RenderLayers,
    pub(super) no_shadow_caster: bool,
    pub(super) shadow_mobility: Option<ShadowMobility3d>,
    pub(super) no_decal_receiver: bool,
    pub(super) transform: Affine3A,
    pub(super) lightmap: Option<DrawLightmap>,
    pub(super) unresolved_lightmap: bool,
    pub(super) multi: Option<MultiDraw>,
    uncertain_winding: bool,
}

impl Draw {
    pub(super) fn winding_variant(&self) -> u8 {
        u8::from(self.reflected) + 2 * u8::from(self.double_sided)
    }
    fn key(&self) -> InstanceKey {
        InstanceKey(self.entity, self.variant, self.instance_ordinal())
    }

    pub(super) fn instance_ordinal(&self) -> Option<usize> {
        self.multi.map(|multi| multi.ordinal)
    }

    pub(super) fn has_lightmap_request(&self) -> bool {
        self.lightmap.is_some() || self.unresolved_lightmap
    }

    pub(super) fn effective_bounds(
        &self,
        cull: &super::batch::RelativeViewCull,
        forward: Vec3,
    ) -> Option<Aabb3d> {
        screen_outline_bounds(
            cull.relative(self.bounds?)?,
            cull.clip,
            forward,
            self.route.screen_outline_width,
        )
    }

    /// Preserve outward rounding when a consumer needs absolute bounds.
    pub(super) fn world_bounds(
        &self,
        cull: &super::batch::RelativeViewCull,
        forward: Vec3,
    ) -> Option<Aabb3d> {
        let bounds = self.bounds?;
        if self.route.screen_outline_width <= 0. {
            return Some(bounds);
        }
        let padding = screen_outline_padding(
            cull.relative(bounds)?,
            cull.clip,
            forward,
            self.route.screen_outline_width,
        )?;
        pad_vertex_bounds(bounds, padding)
    }
}

pub(super) fn screen_outline_bounds(
    bounds: Aabb3d,
    clip: Mat4,
    camera_forward: Vec3,
    screen_width: f32,
) -> Option<Aabb3d> {
    let padding = screen_outline_padding(bounds, clip, camera_forward, screen_width)?;
    pad_vertex_bounds(bounds, padding)
}

fn screen_outline_padding(
    bounds: Aabb3d,
    clip: Mat4,
    camera_forward: Vec3,
    screen_width: f32,
) -> Option<f32> {
    if !(screen_width.is_finite() && screen_width > 0.) {
        return Some(0.);
    }
    let cam_fwd = camera_forward.normalize_or(Vec3::NEG_Z);
    let raw_up = Vec3::new(clip.x_axis.y, clip.y_axis.y, clip.z_axis.y);
    let proj_up = raw_up - cam_fwd * raw_up.dot(cam_fwd);
    let view_y_scale = proj_up.length().max(1e-4);
    let r3 = clip.row(3);
    let center = bounds.center();
    let half = bounds.half_extents();
    let max_w = (r3.x * center.x
        + r3.y * center.y
        + r3.z * center.z
        + r3.w
        + r3.x.abs() * half.x
        + r3.y.abs() * half.y
        + r3.z.abs() * half.z)
        .max(1e-4);
    // Match `shaders/mtoon/mesh.wesl`: NDC extrusion is `2.0 * width` vertically and
    // `2.0 * width / aspect` horizontally (equal world displacement), plus a small safety margin.
    let padding = (2.0 * screen_width * max_w / view_y_scale) * 1.05;
    padding.is_finite().then_some(padding)
}

pub(super) fn pad_vertex_bounds(bounds: Aabb3d, padding: f32) -> Option<Aabb3d> {
    if padding == 0.0 {
        return Some(bounds);
    }
    let padding = f64::from(padding);
    let min = bounds.min().to_array().map(|value| {
        let expanded = f64::from(value) - padding;
        let rounded = expanded as f32;
        if f64::from(rounded) > expanded || rounded == value {
            rounded.next_down()
        } else {
            rounded
        }
    });
    let max = bounds.max().to_array().map(|value| {
        let expanded = f64::from(value) + padding;
        let rounded = expanded as f32;
        if f64::from(rounded) < expanded || rounded == value {
            rounded.next_up()
        } else {
            rounded
        }
    });
    Aabb3d::new(Vec3::from_array(min), Vec3::from_array(max))
}

#[derive(Default)]
struct PrecomputedRigid {
    data: Option<DrawData>,
    bounds: (Option<Aabb3d>, Vec3),
}

fn world_bounds(
    local_bounds: Option<Aabb3d>,
    transform: Affine3A,
    translation_low: Vec3,
) -> (Option<Aabb3d>, Vec3) {
    let bounds = local_bounds.and_then(|bounds| {
        let bounds = bounds.transformed(transform)?;
        if translation_low == Vec3::ZERO {
            Some(bounds)
        } else {
            bounds.transformed(Affine3A::from_translation(translation_low))
        }
    });
    let center = bounds.map_or_else(|| transform.translation.into(), Aabb3d::center);
    (bounds, center)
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
    pub(super) caster_revision: u64,
    pub(super) static_caster_revision: u64,
    caster_changed: bool,
    static_caster_changed: bool,
    pub(super) pose_revisions: Vec<u64>,
    pub(super) materials: MaterialTable,
    pub(super) live_materials: LiveMaterialSnapshots,
    descriptor_shaders: DescriptorShaders,
    pub(super) last_good: HashMap<MaterialId, ShaderMaterial3d>,
    pub(super) joints: Vec<[[f32; 4]; 4]>,
    mesh_snapshots: AssetSnapshots<MeshAsset>,
    material_snapshots: AssetSnapshots<Material3dAsset>,
    pub(super) morph: MorphFrame,
    material_edits: Vec<(usize, Option<Arc<Material3dAsset>>)>,
    deformed_meshes: HashSet<MeshKey>,
    skin_palette: Vec<Mat4>,
    skin_joint_ranges: HashMap<MeshKey, Range<usize>>,
    pub(super) capacity_error: Option<&'static str>,
}

pub(super) fn coverage_alpha(alpha: PsoAlphaMode, stock_transmission: bool) -> PsoAlphaMode {
    if alpha == PsoAlphaMode::Opaque && stock_transmission {
        PsoAlphaMode::Mask
    } else {
        alpha
    }
}

struct StaticCaster<'a> {
    mobility: Option<ShadowMobility3d>,
    disabled: bool,
    mesh: &'a MeshAsset,
    dithered: bool,
    lod_group: bool,
    skinned_multi: bool,
}

fn static_shadow_eligibility(
    flags: StaticCaster<'_>,
    alpha: PsoAlphaMode,
    has_custom: bool,
    live_targets: bool,
    animated_mtoon_uv: bool,
) -> bool {
    if flags.disabled
        || flags.mesh.topology() != MeshTopology::TriangleList
        || flags.dithered
        || flags.lod_group
        || flags.skinned_multi
        || flags.mesh.attributes().skin.is_some()
        || !flags.mesh.morph_targets().is_empty()
        || alpha.blend().is_some()
        || live_targets
        || animated_mtoon_uv
    {
        return false;
    }
    match flags.mobility {
        Some(ShadowMobility3d::Dynamic) => false,
        Some(ShadowMobility3d::Static) => true,
        None => !has_custom && alpha == PsoAlphaMode::Opaque,
    }
}

pub(super) fn caster_geometry(draw: &Draw) -> bool {
    !draw.no_shadow_caster && draw.mesh.0.topology() == MeshTopology::TriangleList
}

impl InstanceTable {
    /// Shared eligibility for shadow submission and per-view fade invalidation.
    pub(super) fn casts_shadow(&self, draw: &Draw) -> bool {
        caster_geometry(draw) && self.materials.get(draw.material).alpha.blend().is_none()
    }

    /// Returns whether `draw` qualifies for cached static directional shadow cascade pages.
    pub(super) fn is_static_shadow_caster(&self, draw: &Draw) -> bool {
        let material = self.materials.get(draw.material);
        static_shadow_eligibility(
            StaticCaster {
                mobility: draw.shadow_mobility,
                disabled: draw.no_shadow_caster,
                mesh: &draw.mesh.0,
                dithered: draw.dithered,
                lod_group: draw.lod_group,
                skinned_multi: draw.multi.is_some_and(|m| m.skinned),
            },
            coverage_alpha(material.alpha, draw.route.stock_transmission),
            material.custom.is_some(),
            material.images.targets().next().is_some()
                || material
                    .custom
                    .as_ref()
                    .is_some_and(|shader| shader.textures().any(|image| image.target().is_some())),
            material.has_animated_mtoon_uv(),
        )
    }

    /// Pre-material-resolution static eligibility check for a MultiMesh host.
    fn is_static_multi_host(
        &self,
        host: &Host,
        mesh: &MeshKey,
        base: Option<&Arc<Material3dAsset>>,
        skinned_multi: bool,
    ) -> bool {
        self.is_static_candidate(host, &mesh.0, base, false, false, skinned_multi)
    }

    fn is_static_candidate(
        &self,
        host: &Host,
        mesh: &MeshAsset,
        base: Option<&Arc<Material3dAsset>>,
        dithered: bool,
        lod_group: bool,
        skinned_multi: bool,
    ) -> bool {
        let base_alpha = base.map_or(PsoAlphaMode::Opaque, |asset| {
            match asset.descriptor().alpha_mode {
                AlphaMode::Opaque => PsoAlphaMode::Opaque,
                AlphaMode::Mask { .. } => PsoAlphaMode::Mask,
                AlphaMode::Blend(mode) => PsoAlphaMode::Blend(mode),
            }
        });
        static_shadow_eligibility(
            StaticCaster {
                mobility: host.shadow_mobility,
                disabled: host.no_shadow_caster,
                mesh,
                dithered,
                lod_group,
                skinned_multi,
            },
            coverage_alpha(base_alpha, host.route.stock_transmission),
            host.has_custom_shader,
            host.live_targets,
            host.animated_mtoon_uv,
        )
    }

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
        self.joints.clear();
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
        self.caster_changed = self.materials.refresh_images(world, inspect, &self.draws);
        self.static_caster_changed = self.caster_changed;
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
        self.mesh_snapshots.prune();
        self.material_snapshots.prune();
        self.live_materials.finish();
        self.skin_joint_ranges
            .retain(|mesh, _| self.deformed_meshes.contains(mesh));
        self.morph.finish(&mut self.data, &mut self.dirty)?;
        Ok(())
    }

    fn resolve_host(
        &mut self,
        world: &World,
        entity: EntityRef<'_>,
        override_material: Option<&Arc<Material3dAsset>>,
        source: (Variant, bool),
        cast: bool,
        receive: bool,
    ) -> (Host, Option<Arc<Material3dAsset>>) {
        let teleport_generation = entity
            .get::<nara_app::SpatialDiscontinuity>()
            .map_or(0, nara_app::SpatialDiscontinuity::generation);
        let no_shadow_caster = !cast || entity.contains::<NotShadowCaster>();
        let shadow_mobility = entity.get::<ShadowMobility3d>().copied();
        let no_shadow_receiver = entity.contains::<NotShadowReceiver>() || !receive;
        let no_decal_receiver = entity.contains::<NotDecalReceiver>();
        let base = override_material.cloned().or_else(|| {
            self.material_snapshots
                .resolve(world, &entity.get::<StandardMaterial>()?.0)
        });
        let material_id = (
            entity.id(),
            MaterialVariantKey::for_draw(entity, source.0, source.1),
        );
        let shader = self.descriptor_shaders.resolve(
            world,
            entity,
            base.as_ref(),
            &material_id,
            &mut self.live_materials,
            &self.last_good,
        );
        let material = MaterialInputs::from_entity(world, entity, base.as_ref(), shader);
        // Scene capture follows the last admitted scene-color route. Its replacement can
        // change that route only after the current submission has finished recording.
        let route = MaterialRoute::new(
            &material,
            self.last_good
                .get(&material_id)
                .map(ShaderMaterial3d::options),
        );
        let mut unresolved_lightmap = false;
        let lightmap = if route.pbr && has_lightmaps(world) {
            draw_lightmap(world, entity, &mut unresolved_lightmap).filter(|map| {
                map.uv_rect.is_valid() && map.intensity.is_finite() && map.intensity >= 0.0
            })
        } else {
            None
        };
        (
            Host {
                material_id,
                material: material.key(),
                has_custom_shader: shader.is_some(),
                live_targets: base
                    .as_ref()
                    .is_some_and(|base| base.textures().any(|t| t.target().is_some()))
                    || shader.is_some_and(|shader| shader.textures().any(|t| t.target().is_some())),
                animated_mtoon_uv: shader.is_none()
                    && base.as_ref().is_some_and(|base| {
                        let desc = base.descriptor();
                        desc.shading_model == ShadingModel3d::MToon
                            && desc.mtoon.as_ref().is_some_and(|m| {
                                m.uv_animation_scroll_x_speed != 0.
                                    || m.uv_animation_scroll_y_speed != 0.
                                    || m.uv_animation_rotation_speed != 0.
                            })
                    }),
                detail_tier: shader.map_or_else(
                    || {
                        if base.as_ref().is_some_and(|asset| {
                            asset.descriptor().shading_model == ShadingModel3d::MToon
                        }) {
                            MaterialLayoutTier::MToon
                        } else {
                            MaterialLayoutTier::FullPbr
                        }
                    },
                    |shader| shader.options().tier,
                ),
                route,
                lightmap,
                unresolved_lightmap,
                teleport_generation,
                no_shadow_caster,
                shadow_mobility,
                no_shadow_receiver,
                no_decal_receiver,
            },
            base,
        )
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
        data.flags |= receiver_flags | (u32::from(route.scene_color) * USES_SCENE_COLOR);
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
            self.draws[slot] = draw;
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
            self.slots.insert(key, slot);
            self.draws.push(draw);
            self.data.push(data);
            self.appearances.push(appearance);
            self.dirty_appearances.push(slot);
            self.dirty.insert(slot);
            slot
        };
        self.mark_live(slot);
        Ok(())
    }

    fn finish_materials(&mut self, world: &World) -> Result<(), &'static str> {
        let mut last_multi = None;
        for (order, material) in &self.material_edits {
            let draw = &mut self.draws[self.order[*order]];
            if let Some((entity, slot)) = last_multi
                && draw.multi.is_some()
                && draw.entity == entity
            {
                self.materials.retain(slot);
                draw.material = slot;
            } else {
                let entity = world.entity(draw.entity);
                let shader = self.descriptor_shaders.resolve(
                    world,
                    entity,
                    material.as_ref(),
                    &draw.material_id,
                    &mut self.live_materials,
                    &self.last_good,
                );
                let inputs = MaterialInputs::from_entity(world, entity, material.as_ref(), shader);
                draw.material = self.materials.acquire(world, inputs)?;
                last_multi = draw.multi.map(|_| (draw.entity, draw.material));
            }
            draw.double_sided =
                self.materials.get(draw.material).double_sided || draw.uncertain_winding;
        }
        let remapped = self.materials.compact();
        if remapped.is_empty() {
            for index in 0..self.material_edits.len() {
                self.update_surface_index(self.order[self.material_edits[index].0])?;
            }
        } else {
            for slot in 0..self.draws.len() {
                let material = &mut self.draws[slot].material;
                if let Some(&replacement) = remapped.get(material) {
                    *material = replacement;
                }
                self.update_surface_index(slot)?;
            }
        }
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
        let removed = self.draws.swap_remove(slot);
        let removed_data = self.data.swap_remove(slot);
        let removed_appearance = self.appearances.swap_remove(slot);
        self.caster_changed |= !removed.no_shadow_caster;
        self.static_caster_changed |= was_static;
        self.slots.remove(&removed.key());
        self.materials.release(removed.material);
        self.dirty.remove(&self.draws.len());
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
