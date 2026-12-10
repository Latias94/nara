use std::{
    collections::{BTreeSet, HashMap, HashSet},
    ops::Range,
    sync::Arc,
};

use bytemuck::{Pod, Zeroable};
use nara_asset::{
    AssetServer, Assets, Handle,
    image::ImageAsset,
    model::{Material3dAsset, MeshAsset, MeshTopology},
};
use nara_core::{Aabb3d, Affine3A, Mat4, Vec3, Vec4};
use nara_ecs::{
    Entity, Ref, World,
    bevy_ecs::{
        change_detection::{DetectChanges, Tick},
        world::{EntityRef, WorldId},
    },
};
use nara_render_core::{RenderImage2d, RenderViewId};
use nara_render_data::{MaterialInstanceData3d, MultiMesh3dInstance, RenderLayers};
use nara_scene::{
    LiveEntityAddress, SceneManager, SceneMember,
    spatial::{ChildOf, GlobalTransform3d, InheritedVisibility, MorphWeights3d},
};

use crate::{
    BaseColorRenderImage, Lightmap3d, Lightmap3dSource, LightmapAtlas3d, LightmapUvRect,
    LightmapUvSet, LodGroup3d, Material3d, Material3dOptions, MaterialLayoutTier, Mesh3d,
    MeshSkin3d, ModelNode3d, ModelScene3d, NotShadowCaster, NotShadowReceiver, SkinnedMesh,
    StandardMaterial, material::LiveMaterialSnapshots, model_scene::ModelMorphWeights,
    vfx::NotDecalReceiver,
};

use super::{
    CachedQuery,
    lod::{DrawRequest, LodFrame, LodViews, Variant},
    material::{Alpha, MaterialImages, SurfaceData},
    mesh::MeshKey,
    morph::MorphFrame,
    scene::{Matrix, SkinWinding, skin_joint_range, skinned_bounds},
};

mod multi;
use multi::{MultiDraw, MultiExtractor, MultiSource};

#[cfg(test)]
#[path = "../../tests/unit/gpu/instances/tests.rs"]
mod tests;

const REFLECTED_TRANSFORM: u32 = 1 << 1;
const REFLECTED_SKIN: u32 = 1 << 3;
const NO_SHADOW_RECEIVER: u32 = 1 << 4;
const USES_SCENE_COLOR: u32 = 1 << 5;

type MeshQuery = (
    EntityRef<'static>,
    &'static Mesh3d,
    &'static GlobalTransform3d,
    &'static InheritedVisibility,
);
type LodQuery = (
    EntityRef<'static>,
    Ref<'static, LodGroup3d>,
    &'static GlobalTransform3d,
    &'static InheritedVisibility,
);

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct DrawData {
    // Position transform stores three rows with the last row implicitly (0, 0, 0, 1).
    world_from_local_rows: [[f32; 4]; 3],
    // Inverse-transpose columns in xyz and the position translation residual in w.
    local_from_world_rows: [[f32; 4]; 3],
    pub(super) skin_offset: u32,
    pub(super) skin_count: u32,
    surface_index: u32,
    flags: u32,
    // The fourth lane stores the signed LOD dither threshold.
    pub(super) morph: [u32; 4],
    pub(super) lightmap_uv_rect: [f32; 4],
    pub(super) lightmap_meta: [u32; 4],
    custom: [u32; 4],
    instance_color: [f32; 4],
}

impl DrawData {
    fn translation_low(&self) -> Vec3 {
        Vec3::from_array(self.local_from_world_rows.map(|column| column[3]))
    }

    pub(super) fn lod_fade(self) -> f32 {
        f32::from_bits(self.morph[3])
    }

    fn from_transform(transform: Affine3A, translation_low: Vec3) -> Option<Self> {
        let model = Mat4::from(transform);
        let determinant = model.determinant();
        if !transform.translation.is_finite() || !determinant.is_finite() || determinant == 0.0 {
            return None;
        }
        let mut normal = model.inverse().transpose();
        normal.x_axis.w = translation_low.x;
        normal.y_axis.w = translation_low.y;
        normal.z_axis.w = translation_low.z;
        normal.is_finite().then(|| Self {
            world_from_local_rows: *model
                .transpose()
                .to_cols_array_2d()
                .first_chunk()
                .expect("three affine rows"),
            local_from_world_rows: *normal
                .to_cols_array_2d()
                .first_chunk()
                .expect("three affine rows"),
            flags: u32::from(determinant < 0.0) * REFLECTED_TRANSFORM,
            ..Self::zeroed()
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct InstanceKey(Entity, Variant, Option<usize>);

pub(super) struct Draw {
    pub(super) entity: Entity,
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
    pub(super) no_decal_receiver: bool,
    pub(super) transform: Affine3A,
    pub(super) lightmap: Option<DrawLightmap>,
    pub(super) multi: Option<MultiDraw>,
    uncertain_winding: bool,
}

impl Draw {
    fn key(&self) -> InstanceKey {
        InstanceKey(self.entity, self.variant, self.instance_ordinal())
    }

    pub(super) fn instance_ordinal(&self) -> Option<usize> {
        self.multi.map(|multi| multi.ordinal)
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct MaterialRoute {
    pub(super) scene_color: bool,
    pub(super) stock_transmission: bool,
    pub(super) pbr: bool,
    pub(super) unlit: bool,
    padding: f32,
}

impl MaterialRoute {
    fn new(material: &MaterialInputs<'_>, last_good: Option<Material3dOptions>) -> Self {
        let stock_transmission = material.shader.is_none()
            && material
                .base
                .is_some_and(|asset| super::material::uses_stock_transmission(asset.descriptor()));
        let requested = material
            .shader
            .map_or_else(Material3dOptions::default, Material3d::options);
        let last_good = last_good.unwrap_or(requested);
        Self {
            scene_color: stock_transmission || last_good.uses_scene_color,
            stock_transmission,
            pbr: requested.tier != MaterialLayoutTier::UnlitCustom
                || last_good.tier != MaterialLayoutTier::UnlitCustom,
            unlit: requested.tier == MaterialLayoutTier::UnlitCustom
                || last_good.tier == MaterialLayoutTier::UnlitCustom,
            padding: requested
                .vertex_bounds_padding
                .max(last_good.vertex_bounds_padding),
        }
    }
}

fn pad_vertex_bounds(bounds: Aabb3d, padding: f32) -> Option<Aabb3d> {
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

struct Deformation {
    skin_offset: u32,
    skin_count: u32,
    winding: SkinWinding,
    morph: [u32; 4],
    bounds: Option<Aabb3d>,
}

fn has_deformation(mesh: &MeshAsset) -> bool {
    mesh.attributes().skin.is_some() || !mesh.default_morph_weights().is_empty()
}

#[derive(Default)]
pub(super) struct InstanceTable {
    stamp: Option<(WorldId, Tick)>,
    synced: bool,
    meshes: CachedQuery<MeshQuery>,
    multi: MultiExtractor,
    lod_groups: CachedQuery<LodQuery>,
    slots: HashMap<InstanceKey, usize>,
    pub(super) lods: LodFrame,
    pub(super) draws: Vec<Draw>,
    pub(super) data: Vec<DrawData>,
    pub(super) order: Vec<usize>,
    pub(super) dirty: BTreeSet<usize>,
    pub(super) materials: MaterialTable,
    pub(super) live_materials: LiveMaterialSnapshots,
    pub(super) last_good: HashMap<Entity, Material3dOptions>,
    pub(super) joints: Vec<Matrix>,
    pub(super) morph: MorphFrame,
    material_edits: Vec<(usize, Option<Arc<Material3dAsset>>)>,
    deformed_meshes: HashSet<MeshKey>,
    skin_palette: Vec<Mat4>,
    skin_joint_ranges: HashMap<MeshKey, Range<usize>>,
    pub(super) capacity_error: Option<&'static str>,
}

impl InstanceTable {
    pub(super) fn begin_extraction(&mut self) {
        self.synced = false;
    }

    pub(super) fn world(&self) -> Option<WorldId> {
        self.stamp.map(|(world, _)| world)
    }

    pub(super) fn take_history(&mut self) -> Self {
        Self {
            stamp: self.stamp,
            lods: self.lods.take_history(),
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
    fn authored_slot(&self, entity: Entity) -> Option<usize> {
        self.slots
            .get(&InstanceKey(entity, Variant::Authored, None))
            .copied()
    }

    pub(super) fn sync(&mut self, world: &World, views: &LodViews) -> bool {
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
        let result = self.extract(world, since, &mut meshes, &mut lod_groups, views);
        if result.is_err() || self.draws.is_empty() {
            let lods = if result.is_ok() {
                std::mem::take(&mut self.lods)
            } else {
                LodFrame::default()
            };
            *self = Self {
                stamp: Some(stamp),
                lods,
                capacity_error: result.err(),
                ..Self::default()
            };
        } else {
            self.capacity_error = None;
        }
        self.meshes = meshes;
        self.lod_groups = lod_groups;
        self.synced = true;
        true
    }

    fn extract(
        &mut self,
        world: &World,
        since: Option<Tick>,
        meshes: &mut CachedQuery<MeshQuery>,
        lod_groups: &mut CachedQuery<LodQuery>,
        views: &LodViews,
    ) -> Result<(), &'static str> {
        self.order.clear();
        self.material_edits.clear();
        self.joints.clear();
        self.morph.clear();
        self.deformed_meshes.clear();
        self.live_materials.begin();
        self.materials.refresh_images(world, since);

        for (entity, mesh, transform, visibility) in meshes.iter(world) {
            if visibility.get() && !entity.contains::<LodGroup3d>() {
                self.extract_draw(
                    world,
                    DrawSource {
                        entity,
                        mesh: &mesh.0,
                        transform: transform.affine(),
                        layers: entity.get::<RenderLayers>().copied().unwrap_or_default(),
                        request: DrawRequest::AUTHORED,
                        lod_group: false,
                        override_material: None,
                        multi: None,
                    },
                )?;
            }
        }
        let mut lods = std::mem::take(&mut self.lods);
        lods.begin();
        for (entity, group, transform, visibility) in lod_groups.iter(world) {
            if !visibility.get() {
                continue;
            }
            let layers = entity.get::<RenderLayers>().copied().unwrap_or_default();
            let authored = entity.get::<Mesh3d>();
            lods.prepare_group(world, views, entity, group, transform, layers);
            for &request in lods.requests() {
                let selected = lods.draw(request.variant);
                if let Some(mesh) = selected
                    .map(|draw| &draw.mesh)
                    .or_else(|| authored.map(|mesh| &mesh.0))
                {
                    self.extract_draw(
                        world,
                        DrawSource {
                            entity,
                            mesh,
                            transform: transform.affine(),
                            layers,
                            request,
                            lod_group: true,
                            override_material: selected.and_then(|draw| {
                                draw.material.as_ref().map(|material| &material.0)
                            }),
                            multi: None,
                        },
                    )?;
                }
            }
        }
        lods.finish(views);
        self.lods = lods;

        let mut multi = std::mem::take(&mut self.multi);
        let result = multi.extract(world, self);
        self.multi = multi;
        result?;

        for slot in (0..self.draws.len()).rev() {
            if self.order.get(self.draws[slot].order) != Some(&slot) {
                self.remove(slot);
            }
        }
        self.finish_materials(world)?;
        self.live_materials.finish();
        self.skin_joint_ranges
            .retain(|mesh, _| self.deformed_meshes.contains(mesh));
        self.morph
            .retain_meshes(|mesh| self.deformed_meshes.contains(mesh));
        Ok(())
    }

    fn extract_draw(&mut self, world: &World, source: DrawSource<'_>) -> Result<(), &'static str> {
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
        let teleport_generation = entity
            .get::<nara_app::SpatialDiscontinuity>()
            .map_or(0, nara_app::SpatialDiscontinuity::generation);
        let no_shadow_caster = !request.shadow || entity.contains::<NotShadowCaster>();
        let no_shadow_receiver = entity.contains::<NotShadowReceiver>()
            || multi.is_some_and(|source| !source.draw.receive_shadows);
        let no_decal_receiver = entity.contains::<NotDecalReceiver>();
        let custom = multi
            .map_or_else(
                || {
                    entity
                        .get::<MaterialInstanceData3d>()
                        .map_or(Vec4::ZERO, |data| data.0)
                },
                |source| source.record.custom,
            )
            .to_array()
            .map(f32::to_bits);
        let color = multi
            .map_or(Vec4::ONE, |source| source.record.color)
            .to_array();
        let shared_deformation = multi.and_then(|source| source.deformation);
        let deformed =
            multi.map_or_else(|| has_deformation(mesh), |_| shared_deformation.is_some());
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
        let shader = self
            .live_materials
            .resolve(world, entity.get::<Material3d>());
        let material = MaterialInputs::get(entity, override_material, shader);
        // Scene capture follows the last admitted scene-color route. Its replacement can
        // change that route only after the current submission has finished recording.
        let route = MaterialRoute::new(&material, self.last_good.get(&entity.id()).copied());
        let lightmap = if route.pbr && has_lightmaps(world) {
            draw_lightmap(world, entity).filter(|map| {
                map.uv_rect.is_valid() && map.intensity.is_finite() && map.intensity >= 0.0
            })
        } else {
            None
        };
        let material_changed =
            previous.is_none_or(|draw| !material.matches(&self.materials.get(draw.material).key));
        self.order.try_reserve(1).map_err(|_| CAPACITY)?;
        let order = self.order.len();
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
            draw.no_decal_receiver = no_decal_receiver;
            draw.lightmap = lightmap;
            draw.multi = multi;
            let flags = &mut self.data[slot].flags;
            if (*flags & NO_SHADOW_RECEIVER != 0) != no_shadow_receiver {
                *flags ^= NO_SHADOW_RECEIVER;
                self.dirty.insert(slot);
            }
            let fade = request.fade.to_bits();
            if self.data[slot].morph[3] != fade {
                self.data[slot].morph[3] = fade;
                self.dirty.insert(slot);
            }
            if self.data[slot].custom != custom {
                self.data[slot].custom = custom;
                self.dirty.insert(slot);
            }
            if self.data[slot].instance_color != color {
                self.data[slot].instance_color = color;
                self.dirty.insert(slot);
            }
            self.order.push(slot);
            return Ok(());
        }

        let previous_data = slot.map(|slot| self.data[slot]);
        let data = if transform_changed {
            DrawData::from_transform(transform, translation_low)
        } else {
            previous_data
        };
        let Some(mut data) = data else { return Ok(()) };
        data.custom = custom;
        data.instance_color = color;
        if let Some(previous) = previous_data {
            data.surface_index = previous.surface_index;
            data.lightmap_uv_rect = previous.lightmap_uv_rect;
            data.lightmap_meta = previous.lightmap_meta;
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
            let bounds = pose.bounds.and_then(|bounds| {
                if let Some(custom) = local_bounds {
                    Aabb3d::new(
                        bounds.min().min(custom.min()),
                        bounds.max().max(custom.max()),
                    )
                } else {
                    Some(bounds)
                }
            });
            (bounds, pose.winding == SkinWinding::Uncertain)
        } else {
            data.skin_offset = 0;
            data.skin_count = 0;
            data.morph = [0; 4];
            data.flags &= REFLECTED_TRANSFORM;
            (Some(local_bounds.unwrap_or_else(|| mesh.0.bounds())), false)
        };
        let bounds = local_bounds.and_then(|bounds| {
            let bounds = bounds.transformed(transform)?;
            if translation_low == Vec3::ZERO {
                Some(bounds)
            } else {
                bounds.transformed(Affine3A::from_translation(translation_low))
            }
        });
        let center = bounds.map_or_else(|| transform.translation.into(), Aabb3d::center);
        let bounds = bounds.and_then(|bounds| pad_vertex_bounds(bounds, route.padding));
        let (material, double_sided) = if material_changed {
            if let Some(slot) = slot {
                self.materials.release(self.draws[slot].material);
            }
            self.material_edits.try_reserve(1).map_err(|_| CAPACITY)?;
            self.material_edits
                .push((order, override_material.cloned()));
            (0, false)
        } else {
            let material = self.draws[slot.expect("retained material")].material;
            (material, self.materials.get(material).double_sided)
        };
        data.morph[3] = request.fade.to_bits();
        let reflected =
            (data.flags & REFLECTED_TRANSFORM != 0) ^ (data.flags & REFLECTED_SKIN != 0);
        data.flags = (data.flags & !(NO_SHADOW_RECEIVER | USES_SCENE_COLOR))
            | (u32::from(no_shadow_receiver) * NO_SHADOW_RECEIVER)
            | (u32::from(route.scene_color) * USES_SCENE_COLOR);
        let draw = Draw {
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
            no_decal_receiver,
            transform,
            lightmap,
            multi,
            uncertain_winding,
        };
        let slot = if let Some(slot) = slot {
            self.draws[slot] = draw;
            if bytemuck::bytes_of(&self.data[slot]) != bytemuck::bytes_of(&data) {
                self.data[slot] = data;
                self.dirty.insert(slot);
            }
            slot
        } else {
            self.draws.try_reserve(1).map_err(|_| CAPACITY)?;
            self.data.try_reserve(1).map_err(|_| CAPACITY)?;
            self.slots.try_reserve(1).map_err(|_| CAPACITY)?;
            let slot = self.draws.len();
            self.slots.insert(key, slot);
            self.draws.push(draw);
            self.data.push(data);
            self.dirty.insert(slot);
            slot
        };
        self.order.push(slot);
        Ok(())
    }

    fn finish_materials(&mut self, world: &World) -> Result<(), &'static str> {
        for (order, material) in &self.material_edits {
            let draw = &mut self.draws[self.order[*order]];
            let entity = world.entity(draw.entity);
            let shader = self
                .live_materials
                .resolve(world, entity.get::<Material3d>());
            let inputs = MaterialInputs::get(entity, material.as_ref(), shader);
            draw.material = self.materials.acquire(world, inputs)?;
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
        let removed = self.draws.swap_remove(slot);
        let removed_data = self.data.swap_remove(slot);
        self.slots.remove(&removed.key());
        self.materials.release(removed.material);
        self.dirty.remove(&self.draws.len());
        if let Some(swapped) = self.draws.get(slot) {
            self.slots.insert(swapped.key(), slot);
            self.order[swapped.order] = slot;
            if bytemuck::bytes_of(&removed_data) != bytemuck::bytes_of(&self.data[slot]) {
                self.dirty.insert(slot);
            }
        }
    }

    fn prepare_deformation(
        &mut self,
        world: &World,
        entity: EntityRef<'_>,
        mesh: &MeshKey,
        world_from_host: Affine3A,
    ) -> Result<Deformation, &'static str> {
        const CAPACITY: &str = "3D skin palette";
        if !self.deformed_meshes.contains(mesh) {
            self.deformed_meshes.insert(mesh.clone());
        }
        let skin = mesh.0.attributes().skin.as_deref();
        let palette = if skin.is_none() {
            &[][..]
        } else if let Some(binding) = entity.get::<MeshSkin3d>() {
            if let Some(host_from_world) = Mat4::from(world_from_host).try_inverse() {
                binding.write_palette(world, host_from_world, &mut self.skin_palette);
                self.skin_palette.as_slice()
            } else {
                &[]
            }
        } else {
            entity
                .get::<SkinnedMesh>()
                .map(SkinnedMesh::joint_matrices)
                .unwrap_or_default()
        };
        let weights = entity.get::<MorphWeights3d>().or_else(|| {
            let source = entity.get::<ModelMorphWeights>()?;
            world.get::<MorphWeights3d>(source.0)
        });
        let (morph, local_bounds) = self.morph.append(
            mesh,
            weights.map_or(&[], |weights| weights.weights.as_slice()),
        );
        let winding = match skin {
            Some(skin) if mesh.0.topology() == MeshTopology::TriangleList => {
                SkinWinding::from_palette(palette, || {
                    self.skin_joint_ranges
                        .entry(mesh.clone())
                        .or_insert_with(|| skin_joint_range(skin))
                        .clone()
                })
            }
            _ => SkinWinding::Positive,
        };
        let palette = match winding {
            SkinWinding::UniformReflection(joint) => std::slice::from_ref(&palette[joint]),
            _ => palette,
        };
        let skin_offset = if palette.is_empty() {
            0
        } else {
            u32::try_from(self.joints.len()).map_err(|_| CAPACITY)?
        };
        let skin_count = u32::try_from(palette.len()).map_err(|_| CAPACITY)?;
        skin_offset.checked_add(skin_count).ok_or(CAPACITY)?;
        self.joints
            .try_reserve(palette.len())
            .map_err(|_| CAPACITY)?;
        self.joints
            .extend(palette.iter().map(Mat4::to_cols_array_2d));
        let bounds = if palette.is_empty() {
            local_bounds
        } else {
            local_bounds.and_then(|bounds| skinned_bounds(bounds, Affine3A::IDENTITY, palette))
        };
        Ok(Deformation {
            skin_offset,
            skin_count,
            winding,
            morph,
            bounds,
        })
    }
}

pub(super) struct DrawLightmap {
    pub(super) atlas: LightmapAtlas3d,
    pub(super) layer: u32,
    pub(super) uv_rect: LightmapUvRect,
    pub(super) uv_set: LightmapUvSet,
    pub(super) intensity: f32,
    pub(super) replaces_diffuse_ibl: bool,
}

pub(super) fn has_lightmaps(world: &World) -> bool {
    world.component_id::<Lightmap3d>().is_some()
        || world.component_id::<Lightmap3dSource>().is_some()
}

fn draw_lightmap(world: &World, entity: EntityRef<'_>) -> Option<DrawLightmap> {
    if let Some(lightmap) = bound_lightmap(world, entity) {
        return Some(lightmap);
    }
    let mut parent = entity.get::<ChildOf>();
    for _ in 0..world.entities().len() {
        let ancestor = parent?.parent();
        let ancestor = world.get_entity(ancestor).ok()?;
        if (ancestor.contains::<ModelNode3d>() || ancestor.contains::<ModelScene3d>())
            && let Some(lightmap) = bound_lightmap(world, ancestor)
        {
            return Some(lightmap);
        }
        parent = ancestor.get::<ChildOf>();
    }
    None
}

fn bound_lightmap(world: &World, entity: EntityRef<'_>) -> Option<DrawLightmap> {
    if let Some(map) = entity.get::<Lightmap3d>() {
        return Some(DrawLightmap {
            atlas: map.atlas.as_ref().clone(),
            layer: map.layer,
            uv_rect: map.uv_rect,
            uv_set: map.uv_set,
            intensity: map.intensity,
            replaces_diffuse_ibl: map.replaces_diffuse_ibl,
        });
    }
    let map = entity.get::<Lightmap3dSource>()?;
    let address = LiveEntityAddress {
        instance: entity.get::<SceneMember>()?.0,
        entity: map.atlas?,
    };
    let atlas = world
        .get_resource::<SceneManager>()?
        .resolve_live_entity(world, address)?;
    Some(DrawLightmap {
        atlas: world.get::<LightmapAtlas3d>(atlas)?.clone(),
        layer: map.layer,
        uv_rect: map.uv_rect,
        uv_set: map.uv_set,
        intensity: map.intensity,
        replaces_diffuse_ibl: map.replaces_diffuse_ibl,
    })
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct MaterialKey {
    base: Option<usize>,
    image: Option<Handle<RenderImage2d>>,
    shader: Option<ShaderKey>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ShaderKey {
    generation: u64,
    digest: [u8; 32],
    uniforms: Option<Arc<[u8]>>,
    resources: [u8; 32],
}

struct MaterialInputs<'a> {
    base: Option<&'a Arc<Material3dAsset>>,
    image: Option<Handle<RenderImage2d>>,
    shader: Option<&'a Material3d>,
}

impl<'a> MaterialInputs<'a> {
    fn get(
        entity: EntityRef<'a>,
        override_material: Option<&'a Arc<Material3dAsset>>,
        shader: Option<&'a Material3d>,
    ) -> Self {
        Self {
            base: override_material
                .or_else(|| entity.get::<StandardMaterial>().map(|material| &material.0)),
            image: entity.get::<BaseColorRenderImage>().map(|image| image.0),
            shader,
        }
    }

    fn base_key(&self) -> Option<usize> {
        self.base.map(|base| Arc::as_ptr(base) as usize)
    }

    fn key(&self) -> MaterialKey {
        MaterialKey {
            base: self.base_key(),
            image: self.image,
            shader: self.shader.map(|shader| ShaderKey {
                generation: shader.material_gen(),
                digest: shader.digest(),
                uniforms: shader.uniform_data().cloned(),
                resources: shader.resource_digest(),
            }),
        }
    }

    fn matches(&self, key: &MaterialKey) -> bool {
        self.base_key() == key.base
            && self.image == key.image
            && match (self.shader, &key.shader) {
                (None, None) => true,
                (Some(shader), Some(key)) => {
                    shader.material_gen() == key.generation
                        && shader.digest() == key.digest
                        && shader.uniform_data() == key.uniforms.as_ref()
                        && shader.resource_digest() == key.resources
                }
                _ => false,
            }
    }
}

pub(super) struct Material {
    pub(super) images: MaterialImages,
    pub(super) alpha: Alpha,
    pub(super) custom: Option<Material3d>,
    double_sided: bool,
    source: Option<Arc<Material3dAsset>>,
    key: MaterialKey,
    references: usize,
}

#[derive(Default)]
pub(super) struct MaterialTable {
    pub(super) entries: Vec<Option<Material>>,
    pub(super) surfaces: Vec<SurfaceData>,
    keys: HashMap<MaterialKey, usize>,
    free: BTreeSet<usize>,
    default: Material3dAsset,
    image_ticks: [Option<Tick>; 2],
}

impl Material {
    pub(super) fn surface_binding(&self) -> (Option<usize>, Option<Handle<RenderImage2d>>) {
        (self.key.base, self.key.image)
    }

    pub(super) fn tier(&self) -> MaterialLayoutTier {
        self.custom
            .as_ref()
            .map_or(MaterialLayoutTier::FullPbr, |material| {
                material.options().tier
            })
    }

    pub(super) fn alpha_mode(&self) -> nara_asset::model::MaterialAlphaMode {
        self.source
            .as_ref()
            .map_or(nara_asset::model::MaterialAlphaMode::Opaque, |asset| {
                asset.descriptor().alpha_mode
            })
    }
}

impl MaterialTable {
    pub(super) fn get(&self, slot: usize) -> &Material {
        self.entries[slot].as_ref().expect("referenced material")
    }

    fn acquire(
        &mut self,
        world: &World,
        inputs: MaterialInputs<'_>,
    ) -> Result<usize, &'static str> {
        const CAPACITY: &str = "3D surface buffer";
        let key = inputs.key();
        if let Some(&slot) = self.keys.get(&key) {
            self.entries[slot]
                .as_mut()
                .expect("resident material")
                .references += 1;
            return Ok(slot);
        }
        let source = inputs.base.cloned();
        let descriptor = source.as_deref().unwrap_or(&self.default).descriptor();
        let images = MaterialImages::capture(world, descriptor, inputs.image);
        let surface = images.surface_data(descriptor);
        let material = Some(Material {
            alpha: descriptor.alpha_mode.into(),
            double_sided: descriptor.double_sided,
            images,
            custom: inputs.shader.cloned(),
            source,
            key: key.clone(),
            references: 1,
        });
        self.keys.try_reserve(1).map_err(|_| CAPACITY)?;
        let slot = if let Some(slot) = self.free.pop_first() {
            self.entries[slot] = material;
            self.surfaces[slot] = surface;
            slot
        } else {
            let slot = self.entries.len();
            self.entries.try_reserve(1).map_err(|_| CAPACITY)?;
            self.surfaces.try_reserve(1).map_err(|_| CAPACITY)?;
            self.entries.push(material);
            self.surfaces.push(surface);
            slot
        };
        self.keys.insert(key, slot);
        Ok(slot)
    }

    fn release(&mut self, slot: usize) {
        let material = self.entries[slot].as_mut().expect("referenced material");
        material.references -= 1;
        if material.references == 0 {
            self.keys.remove(&material.key);
            self.entries[slot] = None;
            self.free.insert(slot);
        }
    }

    fn trim(&mut self) {
        while self.entries.last().is_some_and(Option::is_none) {
            self.entries.pop();
            self.surfaces.pop();
            self.free.remove(&self.entries.len());
        }
    }

    fn compact(&mut self) -> HashMap<usize, usize> {
        let mut remapped = HashMap::new();
        self.trim();
        while let Some(hole) = self.free.pop_first() {
            let last = self.entries.len() - 1;
            self.entries.swap_remove(hole);
            self.surfaces.swap_remove(hole);
            let material = self.entries[hole].as_ref().expect("last live material");
            *self.keys.get_mut(&material.key).expect("resident material") = hole;
            remapped.insert(last, hole);
            self.trim();
        }
        remapped
    }

    fn refresh_images(&mut self, world: &World, since: Option<Tick>) {
        let ticks = [
            world
                .get_resource_ref::<AssetServer>()
                .map(|assets| assets.last_changed()),
            world
                .get_resource_ref::<Assets<ImageAsset>>()
                .map(|assets| assets.last_changed()),
        ];
        if self.image_ticks == ticks && !ticks.iter().flatten().any(|&tick| since == Some(tick)) {
            return;
        }
        self.image_ticks = ticks;
        for (entry, surface) in self.entries.iter_mut().zip(&mut self.surfaces) {
            let Some(material) = entry else { continue };
            let asset = material.source.as_deref().unwrap_or(&self.default);
            if asset.dependencies().next().is_some() {
                material.images =
                    MaterialImages::capture(world, asset.descriptor(), material.key.image);
                *surface = material.images.surface_data(asset.descriptor());
            }
        }
    }
}
