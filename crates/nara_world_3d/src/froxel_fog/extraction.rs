use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_core::{Aabb3d, Affine3A, Mat4, Vec2, Vec3};
use nara_ecs::{Entity, QueryState, World, bevy_ecs::world::WorldId};
use nara_render_3d::TemporalJitter3d;
use nara_render_core::{ExtractedView, RenderFramePacket, RenderViewId, ViewMapping3d};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{Frustum, GlobalTransform, InheritedVisibility};

use nara_render_data_3d::WorldBudgetCount3d;

use super::{FogVolume3d, FogVolumeBlend3d, MAX_FOG_VOLUMES, VolumetricFog3d};
use crate::gpu::{Surface, SurfaceExtraction};

type FogQuery = (Entity, &'static VolumetricFog3d);

#[derive(Default)]
pub(super) struct FogExtraction {
    settings: Option<(WorldId, QueryState<FogQuery>)>,
    surfaces: SurfaceExtraction<FogVolume3d>,
    pub views: HashMap<RenderViewId, FogView>,
    volume_candidates: Vec<(f64, Entity, GpuFogVolume)>,
    pub volume_stats: WorldBudgetCount3d,
}

pub(super) struct FogView {
    pub settings: VolumetricFog3d,
    pub layers: RenderLayers,
    pub volumes: Vec<GpuFogVolume>,
    pub stats: WorldBudgetCount3d,
}

impl FogView {
    pub(super) fn range(&self) -> [f32; 4] {
        let VolumetricFog3d {
            near_plane: near,
            max_distance: far,
            depth_distribution,
            ..
        } = self.settings;
        [near, far, depth_distribution, ((far - near) / near).ln_1p()]
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct GpuFogVolume {
    relative_to_unit: [[f32; 4]; 4],
    albedo_density: [f32; 4],
    emissive_edge: [f32; 4],
    shape_blend_phase: [f32; 4],
}

impl FogExtraction {
    pub fn capture(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.volume_stats = WorldBudgetCount3d::default();
        self.surfaces.capture(world, frames);
        match &mut self.settings {
            Some((id, query)) if *id == world.id() => query.update_archetypes(world),
            slot => *slot = QueryState::try_new(world).map(|query| (world.id(), query)),
        }
        self.views
            .retain(|id, _| self.surfaces.view_layers.contains_key(id));

        for view in frames.iter().flat_map(|frame| frame.views()) {
            let Some(layers) = self.surfaces.view_layers.get(&view.id).map(|v| v.layers()) else {
                continue;
            };
            let atmosphere = self.settings.as_ref().and_then(|(_, query)| {
                query
                    .iter_manual(world)
                    .find(|(entity, fog)| {
                        fog.enabled
                            && world
                                .get::<RenderLayers>(*entity)
                                .is_none_or(|mask| layers.intersects(*mask))
                            && world
                                .get::<InheritedVisibility>(*entity)
                                .is_none_or(|visibility| visibility.get())
                    })
                    .map(|(_, fog)| fog.sanitized())
            });
            let mut settings = atmosphere.unwrap_or_else(|| VolumetricFog3d {
                base_density: 0.0,
                ..Default::default()
            });
            let bounds = view.mapping_3d().and_then(|mapping| {
                let jitter = world
                    .get::<TemporalJitter3d>(view.camera_entity)
                    .copied()
                    .filter(|jitter| jitter.enabled);
                ViewBounds::new(world, view, mapping, jitter)
            });
            let Some(bounds) = bounds else {
                self.views.remove(&view.id);
                continue;
            };
            settings.near_plane = settings.near_plane.max(bounds.near);
            settings.max_distance = settings.max_distance.min(bounds.far);
            if settings.near_plane >= settings.max_distance {
                self.views.remove(&view.id);
                continue;
            }
            self.volume_candidates.clear();
            self.volume_candidates
                .extend(self.surfaces.surfaces.iter().filter_map(|surface| {
                    let mask = world
                        .get::<RenderLayers>(surface.entity)
                        .copied()
                        .unwrap_or_default();
                    if !layers.intersects(mask) {
                        return None;
                    }
                    bounds.volume(surface, settings)
                }));
            let submitted = self.volume_candidates.len();
            let cmp = |a: &(f64, Entity, GpuFogVolume), b: &(f64, Entity, GpuFogVolume)| {
                a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1))
            };
            if submitted > MAX_FOG_VOLUMES {
                self.volume_candidates
                    .select_nth_unstable_by(MAX_FOG_VOLUMES, cmp);
                self.volume_candidates.truncate(MAX_FOG_VOLUMES);
            }
            self.volume_candidates.sort_unstable_by(cmp);
            let applied = self.volume_candidates.len();
            let stats = WorldBudgetCount3d::new(submitted, applied);
            self.volume_stats.record(submitted, applied);
            let has_global_fog = settings.base_density > 0.0
                && (settings.extinction_scale > 0.0
                    || settings.emissive_color.to_vec3().max_element() > 0.0);
            let has_local_fog = self.volume_candidates.iter().any(|(_, _, volume)| {
                volume.albedo_density[3] > 0.0
                    && (settings.extinction_scale > 0.0
                        || volume.emissive_edge[..3]
                            .iter()
                            .any(|channel| *channel > 0.0))
            });
            if !has_global_fog && !has_local_fog {
                self.views.remove(&view.id);
                continue;
            }
            let captured = self.views.entry(view.id).or_insert_with(|| FogView {
                volumes: Vec::new(),
                layers,
                settings,
                stats,
            });
            captured.settings = settings;
            captured.layers = layers;
            captured.stats = stats;
            captured.volumes.clear();
            captured
                .volumes
                .extend(self.volume_candidates.iter().map(|entry| entry.2));
        }
    }
}

struct ViewBounds {
    origin: Vec3,
    forward: Vec3,
    clip: Frustum,
    near: f32,
    far: f32,
}

impl ViewBounds {
    fn new(
        world: &World,
        view: &ExtractedView,
        mapping: ViewMapping3d,
        jitter: Option<TemporalJitter3d>,
    ) -> Option<Self> {
        let world_clip = mapping.world_to_clip_matrix();
        let eye = mapping.clip_to_world_matrix().z_axis;
        let origin = mapping.camera_world_position().or_else(|| {
            if eye.w != 0.0 {
                Some(eye.truncate() / eye.w)
            } else {
                world
                    .get::<GlobalTransform>(view.camera_entity)
                    .map(|global| {
                        world
                            .get_resource::<nara_render_data::CameraPresentationPoses>()
                            .map_or_else(
                                || global.affine(),
                                |poses| poses.resolve(view.camera_entity, global),
                            )
                            .translation
                            .into()
                    })
                    .or_else(|| mapping.ray(Vec2::ZERO).map(|ray| ray.origin()))
            }
        })?;
        let clip = mapping.relative_world_to_clip_matrix().unwrap_or_else(|| {
            let mut clip = world_clip;
            clip.w_axis = (world_clip.as_dmat4() * origin.as_dvec3().extend(1.0)).as_vec4();
            if eye.w != 0.0 {
                clip.w_axis.x = 0.0;
                clip.w_axis.y = 0.0;
                clip.w_axis.w = 0.0;
            }
            clip
        });
        // Use the same reverse-Z planes as the light clusters. Froxels share those
        // clusters, so their sample centers must stay inside the camera depth range.
        let near_plane = (clip.row(3) - clip.row(2)).as_dvec4();
        let forward = near_plane.truncate().try_normalize()?;
        let near = -near_plane.w / near_plane.truncate().dot(forward);
        let far_plane = clip.row(2).as_dvec4();
        let far_scale = -far_plane.truncate().dot(forward);
        let far = if far_scale > 0.0 {
            far_plane.w / far_scale
        } else {
            f64::INFINITY
        };
        // Allow the extreme Halton offsets while culling from the stable view projection.
        let scale = jitter.map_or(0.0, |jitter| jitter.finite_scale().abs());
        let padded = Mat4::from_scale(Vec3::new(
            (1.0 + scale / view.viewport.physical_width as f32).recip(),
            (1.0 + scale / view.viewport.physical_height as f32).recip(),
            1.0,
        )) * clip;
        Some(Self {
            origin,
            forward: forward.as_vec3(),
            clip: Frustum::from_clip_matrix(padded)?,
            near: near as f32,
            far: far as f32,
        })
    }

    fn volume(
        &self,
        surface: &Surface<FogVolume3d>,
        settings: VolumetricFog3d,
    ) -> Option<(f64, Entity, GpuFogVolume)> {
        let volume = surface.component.sanitized();
        if volume.half_extents.min_element() == 0.0
            || (volume.density == 0.0 && volume.blend_mode != FogVolumeBlend3d::Override)
        {
            return None;
        }
        let offset = surface.world_from_local.translation.as_dvec3() - self.origin.as_dvec3();
        let mut relative_from_local = surface.world_from_local;
        relative_from_local.translation = offset.as_vec3().into();
        let bounds = Aabb3d::new(-volume.half_extents, volume.half_extents)?
            .transformed(relative_from_local)?;
        let center = bounds.center();
        let half = bounds.half_extents();
        let depth = center.dot(self.forward);
        let radius = half.dot(self.forward.abs());
        if depth - radius > settings.max_distance
            || depth + radius < settings.near_plane
            || !self.clip.intersects_aabb(bounds)
        {
            return None;
        }

        let unit_from_local = Affine3A::from_scale(volume.half_extents.recip());
        let mut local_from_relative = surface.local_from_world;
        local_from_relative.translation = (-surface.local_from_world.matrix3.as_dmat3() * offset)
            .as_vec3()
            .into();
        let relative_to_unit = Mat4::from(unit_from_local * local_from_relative);
        if !relative_to_unit.is_finite() {
            return None;
        }
        let nearest = (center.abs() - half).max(Vec3::ZERO).as_dvec3();
        Some((
            nearest.length_squared(),
            surface.entity,
            GpuFogVolume {
                relative_to_unit: relative_to_unit.to_cols_array_2d(),
                albedo_density: volume.albedo.to_vec3().extend(volume.density).to_array(),
                emissive_edge: volume
                    .emissive
                    .to_vec3()
                    .extend(volume.edge_falloff)
                    .to_array(),
                shape_blend_phase: [
                    volume.shape as u32 as f32,
                    volume.blend_mode as u32 as f32,
                    volume.anisotropy_override.unwrap_or(settings.anisotropy),
                    0.0,
                ],
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_render_core::{Extent2d, ViewportRect};
    use nara_render_data::CameraProjection;

    #[test]
    fn fog_volume_overflow_tracks_submitted_and_dropped_and_keeps_nearest() {
        let mut world = World::new();
        let camera = world.spawn_empty().id();
        let viewport = ViewportRect::from_extent(Extent2d::new(64, 64).unwrap()).unwrap();
        let mapping = CameraProjection::Perspective {
            fov_y: std::f32::consts::FRAC_PI_3,
            near: 0.1,
            far: Some(400.0),
        }
        .view_mapping(Mat4::IDENTITY, viewport)
        .unwrap();
        let frame = crate::gpu::test_frame(&world, [(camera, mapping)]);
        let total = MAX_FOG_VOLUMES + 7;
        for i in 0..total {
            // Place volumes farther first so nearest volumes have the highest entity indices.
            let z = -(10.0 + (total - i) as f32 * 2.0);
            world.spawn((
                FogVolume3d {
                    half_extents: Vec3::splat(1.0),
                    density: 0.25,
                    ..Default::default()
                },
                GlobalTransform::from(nara_scene::spatial::Transform::from_xyz(0.0, 0.0, z)),
                InheritedVisibility::VISIBLE,
            ));
        }
        let mut extraction = FogExtraction::default();
        extraction.capture(&world, &[&frame]);
        assert_eq!(
            extraction.volume_stats,
            WorldBudgetCount3d::new(total, MAX_FOG_VOLUMES)
        );
        assert_eq!(extraction.volume_stats.dropped(), 7);
        let view = &extraction.views[&frame.views()[0].id];
        assert_eq!(view.volumes.len(), MAX_FOG_VOLUMES);
        assert_eq!(view.stats, WorldBudgetCount3d::new(total, MAX_FOG_VOLUMES));
    }
}
