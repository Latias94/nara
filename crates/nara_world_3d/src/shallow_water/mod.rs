#[cfg(feature = "render")]
pub(crate) mod gpu;
pub mod solver_cpu;

use std::collections::HashMap;

use nara_app::{
    FixedBytes, FixedCapturedResource, FixedCheckpointError, FixedResourceCheckpoint,
    FixedRestorePhase,
};
#[cfg(any(feature = "render", test))]
use nara_asset::Heightfield3dAsset;
use nara_core::{Affine3A, Vec2, Vec3};
use nara_ecs::{
    Entity, Resource, SystemParam, World,
    prelude::{Query, Res, ResMut},
};
#[cfg(any(feature = "render", test))]
use nara_render_data_3d::ShallowWaterInitialFill3d;
use nara_render_data_3d::{
    HydrologyField3d, HydrologyShallowWater3d, ShallowWaterBoundary3d, ShallowWaterDomain3d,
    ShallowWaterSource3d, WaterExclusion3d, Waterfall3d,
};
use nara_scene::{
    WorldOriginOffset3d,
    spatial::{GlobalTransform, InheritedVisibility, Visibility},
};

use self::solver_cpu::{
    BedBakeKey, ShallowWaterCpuSolver, SweSourceCpu, affine_with_origin_f64, bake_bed_4x4,
    compute_bed_bake_key,
};
use crate::Terrain3d;

fn domain_overlaps_footprint_xz(
    domain_inv: Affine3A,
    domain_size: Vec2,
    other_world: Affine3A,
    other_half_xz: Vec2,
) -> bool {
    let rel = domain_inv * other_world;
    let hx = rel.matrix3.x_axis.x.abs() * other_half_xz.x
        + rel.matrix3.z_axis.x.abs() * other_half_xz.y
        + 1.0;
    let hz = rel.matrix3.x_axis.z.abs() * other_half_xz.x
        + rel.matrix3.z_axis.z.abs() * other_half_xz.y
        + 1.0;
    let half = domain_size * 0.5;
    rel.translation.x.abs() <= half.x + hx && rel.translation.z.abs() <= half.y + hz
}

#[cfg(any(feature = "render", test))]
fn terrain_fully_covers_domain_xz(
    rel_domain_from_terrain: Affine3A,
    domain_size: Vec2,
    asset: &Heightfield3dAsset,
) -> bool {
    let terrain_size = asset.size();
    if asset.columns() < 2
        || asset.rows() < 2
        || !terrain_size.is_finite()
        || terrain_size.x <= 0.0
        || terrain_size.y <= 0.0
    {
        return false;
    }
    let terrain_from_domain = rel_domain_from_terrain.inverse();
    if !terrain_from_domain.is_finite() {
        return false;
    }
    let dom_half = domain_size * 0.5;
    let ter_half = terrain_size * 0.5;
    for sx in [-1.0_f32, 1.0] {
        for sz in [-1.0_f32, 1.0] {
            let p = terrain_from_domain.transform_point3(Vec3::new(
                sx * dom_half.x,
                0.0,
                sz * dom_half.y,
            ));
            if !p.is_finite() || p.x.abs() > ter_half.x || p.z.abs() > ter_half.y {
                return false;
            }
        }
    }
    true
}

/// Computes conservative domain-local Y frustum bounds `[min_y, max_y]` from intersecting
/// terrain `height_range()`, fallback `0.0` bed on partial coverage, initial fill, boundary stage,
/// and inflow headroom instead of a hardcoded `±32.0 m` slab.
#[cfg(any(feature = "render", test))]
pub(crate) fn shallow_water_local_y_bounds(
    domain: &ShallowWaterDomain3d,
    local_from_world: Affine3A,
    terrains: &[(Affine3A, &Heightfield3dAsset)],
    has_inflow: bool,
) -> [f32; 2] {
    let mut min_bed = f32::INFINITY;
    let mut max_bed = f32::NEG_INFINITY;
    let mut fully_covered = false;
    for &(terrain_world, asset) in terrains {
        let (lo, hi) = asset.height_range();
        if !lo.is_finite() || !hi.is_finite() {
            continue;
        }
        let rel = local_from_world * terrain_world;
        if !rel.is_finite() {
            continue;
        }
        if !fully_covered && terrain_fully_covers_domain_xz(rel, domain.size, asset) {
            fully_covered = true;
        }
        let half_xz = asset.size() * 0.5;
        let mid_y = 0.5 * (lo + hi);
        let half_y = 0.5 * (hi - lo).max(0.0);
        let center_y = rel.translation.y + rel.matrix3.y_axis.y * mid_y;
        let extent_y = rel.matrix3.x_axis.y.abs() * half_xz.x
            + rel.matrix3.y_axis.y.abs() * half_y
            + rel.matrix3.z_axis.y.abs() * half_xz.y;
        if center_y.is_finite() && extent_y.is_finite() {
            min_bed = min_bed.min(center_y - extent_y);
            max_bed = max_bed.max(center_y + extent_y);
        }
    }
    if !min_bed.is_finite() || !max_bed.is_finite() {
        min_bed = 0.0;
        max_bed = 0.0;
    } else if !fully_covered {
        // Cells uncovered by any terrain heightfield bake to fallback bed height 0.0.
        min_bed = min_bed.min(0.0);
        max_bed = max_bed.max(0.0);
    }
    let mut min_y = min_bed;
    let mut max_y = max_bed;
    match domain.initial_fill {
        ShallowWaterInitialFill3d::Dry => {}
        ShallowWaterInitialFill3d::UniformStage { stage_y } if stage_y.is_finite() => {
            min_y = min_y.min(stage_y);
            max_y = max_y.max(stage_y);
        }
        ShallowWaterInitialFill3d::UniformDepth { depth } if depth.is_finite() => {
            max_y = max_y.max(max_bed + depth.max(0.0));
        }
        ShallowWaterInitialFill3d::DamSplit {
            low_stage_y,
            high_stage_y,
            ..
        } => {
            if low_stage_y.is_finite() {
                min_y = min_y.min(low_stage_y);
                max_y = max_y.max(low_stage_y);
            }
            if high_stage_y.is_finite() {
                min_y = min_y.min(high_stage_y);
                max_y = max_y.max(high_stage_y);
            }
        }
        _ => {}
    }
    if let ShallowWaterBoundary3d::ConstantStage { stage_y } = domain.boundary_mode
        && stage_y.is_finite()
    {
        min_y = min_y.min(stage_y);
        max_y = max_y.max(stage_y);
    }
    let headroom = if has_inflow { 8.0 } else { 4.0 };
    [min_y - 1.0, max_y + headroom]
}

/// Vertical tolerance for coupling a waterfall plunge impact into a shallow-water domain (P1-9).
fn waterfall_hits_domain_3d(local: Vec3, domain_size: Vec2, impact_radius: f32) -> bool {
    let half = domain_size * 0.5 + Vec2::splat(impact_radius);
    let vert_tol = (impact_radius + 3.0).max(2.5);
    local.x.abs() <= half.x && local.z.abs() <= half.y && local.y.abs() <= vert_tol
}

type DomainRow<'a> = (
    Entity,
    &'a ShallowWaterDomain3d,
    &'a GlobalTransform,
    Option<&'a InheritedVisibility>,
);
type TerrainRow<'a> = (
    &'a Terrain3d,
    &'a GlobalTransform,
    Option<&'a InheritedVisibility>,
);
type ExclusionRow<'a> = (
    &'a WaterExclusion3d,
    &'a GlobalTransform,
    &'a InheritedVisibility,
    &'a Visibility,
);
type SourceRow<'a> = (
    Entity,
    &'a ShallowWaterSource3d,
    &'a GlobalTransform,
    Option<&'a InheritedVisibility>,
);
type WaterfallRow<'a> = (Entity, &'a Waterfall3d, Option<&'a InheritedVisibility>);

/// Resident CPU solvers for `cpu_simulation: true` [`ShallowWaterDomain3d`] entities,
/// stepped in `SpatialFixedSet::UpdateWater` and published into [`HydrologyField3d`].
#[derive(Clone, Default, Resource)]
pub(crate) struct ShallowWaterCpuRegistry {
    solvers: HashMap<Entity, (u32, BedBakeKey, ShallowWaterCpuSolver)>,
    snapshots: Vec<HydrologyShallowWater3d>,
}

impl FixedResourceCheckpoint for ShallowWaterCpuRegistry {
    const KEY: &'static str = "nara.world3d.shallow_water_cpu.v1";

    fn optional() -> bool {
        true
    }

    fn restored_absence(world: &mut World) {
        if let Some(mut field) = world.get_resource_mut::<HydrologyField3d>() {
            field.set_shallow_domains(std::iter::empty());
        }
    }

    fn related(&self, _world: &World, entities: &mut Vec<Entity>) {
        entities.extend(self.solvers.keys().copied());
    }

    fn encode(&self, _world: &World, out: &mut FixedBytes<'_>) {
        let mut entries: Vec<_> = self
            .solvers
            .iter()
            .map(|(&entity, (rev, key, solver))| (out.order(entity), entity, *rev, *key, solver))
            .collect();
        entries.sort_unstable_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.3.resolution.cmp(&b.3.resolution))
                .then_with(|| a.3.size_bits.cmp(&b.3.size_bits))
        });
        out.len_prefix(entries.len());
        for (_, entity, rev, key, solver) in entries {
            out.entity(entity);
            out.u64(u64::from(rev));
            out.u64(u64::from(key.resolution));
            out.u64(u64::from(key.size_bits[0]));
            out.u64(u64::from(key.size_bits[1]));
            out.floats([
                solver.size.x,
                solver.size.y,
                solver.gravity,
                solver.manning_n,
                solver.dry_epsilon,
            ]);
            out.u64(u64::from(solver.resolution));
            match solver.boundary_mode {
                ShallowWaterBoundary3d::ClosedWall => out.tag(0),
                ShallowWaterBoundary3d::OpenOutflow => out.tag(1),
                ShallowWaterBoundary3d::ConstantStage { stage_y } => {
                    out.tag(2);
                    out.f32(stage_y);
                }
            }
            let bed = solver.bed();
            out.len_prefix(bed.len());
            out.floats(bed.iter().copied());
            out.len_prefix(solver.state.len());
            for cell in &solver.state {
                out.floats(*cell);
            }
        }
    }

    fn capture(&self, _world: &World) -> Result<FixedCapturedResource, FixedCheckpointError> {
        let saved_solvers = self.solvers.clone();
        let saved_snapshots = self.snapshots.clone();
        Ok(FixedCapturedResource {
            preflight: None,
            restore: Box::new(move |world, phase| {
                match phase {
                    FixedRestorePhase::Write => {
                        world.insert_resource(ShallowWaterCpuRegistry {
                            solvers: saved_solvers.clone(),
                            snapshots: saved_snapshots.clone(),
                        });
                    }
                    FixedRestorePhase::Finalize => {
                        if let Some(mut field) = world.get_resource_mut::<HydrologyField3d>() {
                            field.set_shallow_domains(saved_snapshots.clone());
                        }
                    }
                    FixedRestorePhase::Prune => {}
                }
                Ok(())
            }),
        })
    }
}

#[derive(SystemParam)]
pub(crate) struct ShallowWaterCpuInputs<'w, 's> {
    time: Res<'w, nara_app::FixedTime>,
    origin: Option<Res<'w, WorldOriginOffset3d>>,
    registry: ResMut<'w, ShallowWaterCpuRegistry>,
    field: ResMut<'w, HydrologyField3d>,
    domains: Query<'w, 's, DomainRow<'static>>,
    terrains: Query<'w, 's, TerrainRow<'static>>,
    exclusions: Query<'w, 's, ExclusionRow<'static>>,
    sources: Query<'w, 's, SourceRow<'static>>,
    waterfalls: Query<'w, 's, WaterfallRow<'static>>,
}

/// Fixed-update system driving `cpu_simulation: true` shallow-water domains into [`HydrologyField3d`].
pub(crate) fn update_cpu_shallow_water_system(mut inputs: ShallowWaterCpuInputs<'_, '_>) {
    // 10B-7: collect valid active CPU domains FIRST and early-exit when 0 enabled domains exist
    // so worlds without CPU shallow water skip terrain/exclusion/waterfall scans completely.
    let mut active_domains: Vec<_> = inputs
        .domains
        .iter()
        .filter_map(|(entity, domain, global, vis)| {
            if !domain.cpu_simulation || !domain.is_valid() || vis.is_some_and(|v| !v.get()) {
                return None;
            }
            let sanitized = domain.sanitized();
            let world_xform = global.affine();
            let inv = world_xform.inverse();
            if !world_xform.is_finite() || !inv.is_finite() {
                return None;
            }
            Some((entity, sanitized, world_xform, inv))
        })
        .collect();
    if active_domains.is_empty() {
        if !inputs.registry.solvers.is_empty() || !inputs.registry.snapshots.is_empty() {
            inputs.registry.solvers.clear();
            inputs.registry.snapshots.clear();
            inputs.field.set_shallow_domains(std::iter::empty());
        }
        return;
    }
    active_domains.sort_unstable_by_key(|(entity, ..)| *entity);

    let dt = inputs.time.delta().as_secs_f32();
    let origin = inputs
        .origin
        .as_deref()
        .copied()
        .unwrap_or_default()
        .accumulated_offset;
    let mut live_entities = Vec::with_capacity(active_domains.len());
    let terrain_list: Vec<_> = inputs
        .terrains
        .iter()
        .filter(|(t, _, vis)| !t.settings.is_vista && vis.is_none_or(|v| v.get()))
        .map(|(t, g, _)| {
            let xform = g.affine();
            (
                t.heightfield.id(),
                t.heightfield.generation(),
                t.settings.render_layers,
                t.heightfield.size() * 0.5,
                xform,
                affine_with_origin_f64(xform, origin),
                t.heightfield.as_ref(),
            )
        })
        .collect();
    let barrier_list: Vec<_> = inputs
        .exclusions
        .iter()
        .filter(|(vol, _, inh, vis)| vol.enabled && inh.get() && **vis != Visibility::Hidden)
        .map(|(vol, g, _, _)| {
            let xform = g.affine();
            let half = vol.half_extents().unwrap_or(Vec3::ONE);
            (
                *vol,
                Vec2::new(half.x, half.z),
                xform,
                affine_with_origin_f64(xform, origin),
            )
        })
        .collect();

    let active_domains_ref = active_domains.as_slice();
    let mut ordered_sources: Vec<_> = inputs
        .sources
        .iter()
        .filter_map(|(entity, src, sg, svis)| {
            if svis.is_some_and(|v| !v.get()) {
                return None;
            }
            Some((entity, src.sanitized()?, sg.translation()))
        })
        .collect();
    ordered_sources.sort_unstable_by_key(|(entity, ..)| *entity);

    let mut ordered_waterfalls: Vec<_> = inputs
        .waterfalls
        .iter()
        .filter(|(_, wf, vis)| wf.enabled && vis.is_none_or(|v| v.get()))
        .map(|(entity, wf, _)| (entity, wf))
        .collect();
    ordered_waterfalls.sort_unstable_by_key(|(entity, _)| *entity);

    let waterfall_impacts: Vec<_> = ordered_waterfalls
        .into_iter()
        .flat_map(|(_, wf)| {
            let layers = wf.render_layers;
            wf.plunge_impacts(4).into_iter().map(move |imp| {
                let rel = Vec3::new(
                    (imp.world_position[0] - origin[0]) as f32,
                    (imp.world_position[1] - origin[1]) as f32,
                    (imp.world_position[2] - origin[2]) as f32,
                );
                let match_count = active_domains_ref
                    .iter()
                    .filter(|(_, d, _, inv)| {
                        layers.intersects(d.render_layers)
                            && waterfall_hits_domain_3d(
                                inv.transform_point3(rel),
                                d.size,
                                imp.radius,
                            )
                    })
                    .count()
                    .max(1);
                (layers, imp, rel, match_count as f32)
            })
        })
        .collect();

    let mut snapshots = Vec::with_capacity(active_domains.len());
    for &(entity, domain, world_xform, inv) in &active_domains {
        live_entities.push(entity);
        let res = domain.resolved_resolution(256);
        let domain_abs = affine_with_origin_f64(world_xform, origin);
        // P2-10: filter bed-bake terrains and exclusions by render_layers and domain footprint.
        let mut dom_terrain_keys = Vec::new();
        let mut dom_terrain_assets = Vec::new();
        for &(id, generation, layers, half_xz, xform, abs_mat, asset) in &terrain_list {
            if layers.intersects(domain.render_layers)
                && domain_overlaps_footprint_xz(inv, domain.size, xform, half_xz)
            {
                dom_terrain_keys.push((id, generation, abs_mat));
                dom_terrain_assets.push((xform, asset));
            }
        }
        let mut dom_barrier_keys = Vec::new();
        let mut dom_barriers = Vec::new();
        for &(vol, half_xz, xform, abs_mat) in &barrier_list {
            if vol.render_layers.intersects(domain.render_layers)
                && domain_overlaps_footprint_xz(inv, domain.size, xform, half_xz)
            {
                dom_barrier_keys.push((vol, abs_mat));
                dom_barriers.push((vol, xform));
            }
        }
        let key = compute_bed_bake_key(
            domain.size,
            res,
            domain_abs,
            &dom_terrain_keys,
            &dom_barrier_keys,
        );
        // P1-7: only replay initial_fill on missing entry, explicit reset_revision change, or
        // resolution/grid-size topology change; preserve live water state on bed-only updates.
        let needs_recreate =
            inputs
                .registry
                .solvers
                .get(&entity)
                .is_none_or(|(rev, old_key, _)| {
                    *rev != domain.reset_revision
                        || old_key.resolution != key.resolution
                        || old_key.size_bits != key.size_bits
                });
        if needs_recreate {
            let bed = bake_bed_4x4(
                domain.size,
                res,
                world_xform,
                &dom_terrain_assets,
                &dom_barriers,
            );
            let solver = ShallowWaterCpuSolver::new(&domain, res, bed);
            inputs
                .registry
                .solvers
                .insert(entity, (domain.reset_revision, key, solver));
        } else if let Some((_, old_key, solver)) = inputs.registry.solvers.get_mut(&entity)
            && *old_key != key
        {
            let bed = bake_bed_4x4(
                domain.size,
                res,
                world_xform,
                &dom_terrain_assets,
                &dom_barriers,
            );
            solver.update_bed_preserving_state(bed);
            *old_key = key;
        }
        let (_, _, solver) = inputs.registry.solvers.get_mut(&entity).unwrap();
        // P2-8: always sync mutable solver params into live CPU solver without resetting state.
        solver.sync_params(&domain);

        let mut local_sources = Vec::new();
        for &(_, src, world_pos) in &ordered_sources {
            if !src.render_layers.intersects(domain.render_layers) {
                continue;
            }
            let local = inv.transform_point3(world_pos);
            let half = domain.size * 0.5 + Vec2::splat(src.radius);
            if local.x.abs() <= half.x && local.z.abs() <= half.y {
                let vel3 =
                    inv.transform_vector3(Vec3::new(src.velocity_hint.x, 0.0, src.velocity_hint.y));
                if vel3.is_finite() {
                    local_sources.push(SweSourceCpu {
                        local_xz: Vec2::new(local.x, local.z),
                        radius: src.radius,
                        flow_rate_m3_s: src.flow_rate_m3_s,
                        velocity_hint: Vec2::new(vel3.x, vel3.z),
                        foam_injection: src.foam_injection,
                    });
                }
            }
        }
        for &(wf_layers, impact, rel, split_denom) in &waterfall_impacts {
            if !wf_layers.intersects(domain.render_layers) {
                continue;
            }
            let local = inv.transform_point3(rel);
            if waterfall_hits_domain_3d(local, domain.size, impact.radius) {
                let vel = inv.transform_vector3(impact.velocity);
                if vel.is_finite() {
                    local_sources.push(SweSourceCpu {
                        local_xz: Vec2::new(local.x, local.z),
                        radius: impact.radius,
                        flow_rate_m3_s: impact.flow_rate_m3_s / split_denom,
                        velocity_hint: Vec2::new(vel.x, vel.z),
                        foam_injection: impact.strength.clamp(0.0, 4.0),
                    });
                }
            }
        }
        solver.step(dt, &local_sources);
        snapshots.push(solver.snapshot(world_xform, origin, domain.render_layers));
    }
    inputs
        .registry
        .solvers
        .retain(|entity, _| live_entities.contains(entity));
    inputs.registry.snapshots = snapshots.clone();
    inputs.field.set_shallow_domains(snapshots);
}

#[cfg(feature = "render")]
mod feature {
    use std::collections::HashMap;

    use nara_asset::Heightfield3dAsset;
    use nara_core::{Aabb3d, Affine3A, Mat3, Mat4, Vec2, Vec3};
    use nara_ecs::{
        Entity, World,
        bevy_ecs::{query::QueryState, world::WorldId},
    };
    use nara_render_3d::{
        FeatureDescriptor, FeatureFlags, FeatureSurfaceOutputs, FeatureTextureRead,
        RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dStage, RenderFeature3dView,
        ViewBlackboard, ViewVisibility,
    };
    use nara_render_core::{
        ExtractedView, RenderFramePacket, RenderViewId,
        gpu::{GpuAllocationId, RenderBudgetPreset, WgpuRenderError},
    };
    use nara_render_data_3d::{
        ShallowWaterBoundary3d, ShallowWaterDomain3d, ShallowWaterInitialFill3d, WaterExclusion3d,
    };
    use nara_scene::{WorldOriginOffset3d, spatial::Visibility};

    use super::{
        DomainRow, ExclusionRow, SourceRow, TerrainRow, WaterfallRow, domain_overlaps_footprint_xz,
        gpu::{
            MAX_SWE_SOURCES, ReactiveViewUniform, ShallowWaterDomainGpu, ShallowWaterGpuState,
            ShallowWaterUniform, SweParams, SweSourceGpu, push_aligned_bytes, shallow_preset_caps,
        },
        shallow_water_local_y_bounds,
        solver_cpu::{
            BedBakeKey, MAX_SWE_VELOCITY, SweSourceCpu, affine_with_origin_f64, bake_bed_4x4,
            compute_bed_bake_key, compute_cfl_speed_floor, compute_source_kernel_norm,
        },
        waterfall_hits_domain_3d,
    };
    use crate::gpu::{SurfaceFrustum, finite, padded_mat3, rgb};

    struct ExtractedDomain {
        entity: Entity,
        component: ShallowWaterDomain3d,
        world_from_local: Affine3A,
        local_from_world: Affine3A,
        local_y_bounds: [f32; 2],
        bed_key: BedBakeKey,
        resolution: u32,
        sources: Vec<SweSourceCpu>,
        // Always retained in extract() so prepare() can bake accurately after epoch reset,
        // clear_caches(), or budget eviction.
        terrains_for_bake: Vec<(Affine3A, std::sync::Arc<Heightfield3dAsset>)>,
        barriers_for_bake: Vec<(WaterExclusion3d, Affine3A)>,
    }

    struct PreparedDraw {
        resolution: u32,
        pipeline: wgpu::RenderPipeline,
        bindings: wgpu::BindGroup,
        uniform_offset: u32,
    }

    struct PreparedReactive {
        entity: Entity,
        resolution: u32,
        uniform_buf: wgpu::Buffer,
        uniform_id: GpuAllocationId,
        uniform_offset: u32,
        pipeline: Option<wgpu::RenderPipeline>,
        bindings: Option<wgpu::BindGroup>,
    }

    /// Simulates and renders localized [`ShallowWaterDomain3d`] pools, dam breaks, and spillways
    /// using well-balanced Audusse/Rusanov SWE with even indirect CFL dispatch and smooth
    /// 6-neighbor wet-only dry-edge shorelines.
    #[derive(Default)]
    pub struct ShallowWaterFeature3d {
        compute_unavailable: bool,
        world_id: Option<WorldId>,
        preset: Option<RenderBudgetPreset>,
        domain_query: Option<QueryState<DomainRow<'static>>>,
        terrain_query: Option<QueryState<TerrainRow<'static>>>,
        exclusion_query: Option<QueryState<ExclusionRow<'static>>>,
        source_query: Option<QueryState<SourceRow<'static>>>,
        waterfall_query: Option<QueryState<WaterfallRow<'static>>>,
        domains: Vec<ExtractedDomain>,
        visible: HashMap<RenderViewId, Vec<usize>>,
        gpu: Option<ShallowWaterGpuState>,
        lighting: Option<wgpu::BindGroup>,
        uniform_bytes: Vec<u8>,
        draws: Vec<PreparedDraw>,
        reactive: HashMap<RenderViewId, Vec<PreparedReactive>>,
    }

    impl ShallowWaterFeature3d {
        /// Returns the live persistent `state_a` (`Rgba32Float`: `h, hu, hv, foam`) texture for
        /// `entity`, allowing GPU verification tests to inspect simulated water depth & momentum.
        pub fn state_texture(&self, entity: Entity) -> Option<&wgpu::Texture> {
            self.gpu
                .as_ref()?
                .domains
                .get(&entity)
                .map(|dom| &dom.state_a_tex)
        }

        #[cfg(test)]
        pub(super) fn extracted_bake_inputs_len(&self, entity: Entity) -> Option<(usize, usize)> {
            self.domains
                .iter()
                .find(|d| d.entity == entity)
                .map(|d| (d.terrains_for_bake.len(), d.barriers_for_bake.len()))
        }
    }

    impl RenderFeature3d for ShallowWaterFeature3d {
        fn name(&self) -> &'static str {
            "world.shallow_water"
        }

        fn prepare_device(
            &mut self,
            capabilities: nara_render_core::gpu::GpuCapabilitiesSummary,
            _backend: wgpu::Backend,
        ) {
            self.compute_unavailable = !capabilities.supports_compute_storage_textures();
        }

        fn descriptor(&self) -> FeatureDescriptor {
            FeatureDescriptor {
                flags: FeatureFlags::WRITE_REACTIVE_MASK
                    | FeatureFlags::SCENE_COLOR
                    | FeatureFlags::OPAQUE_DEPTH
                    | FeatureFlags::SCENE_LIGHTING
                    | FeatureFlags::SHADOW_CASCADES,
                shared_reads: &[FeatureTextureRead {
                    key: crate::CLOUD_LIGHT_MASK,
                    hook: nara_render_3d::FeatureHook::Prepare,
                    optional: true,
                }],
                ..FeatureDescriptor::new(RenderFeature3dStage::BeforeTransparent)
            }
        }

        fn is_active_for_view(&self, view: &ExtractedView) -> bool {
            self.visible.contains_key(&view.id)
        }

        fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
            if let Some(gpu) = self.gpu.as_mut() {
                for dom in gpu.domains.values_mut() {
                    dom.lifecycle.clear_stepped();
                }
            }
            if self.compute_unavailable {
                self.domains.clear();
                self.visible.clear();
                return;
            }
            if self.world_id != Some(world.id()) {
                self.domain_query = None;
                self.terrain_query = None;
                self.exclusion_query = None;
                self.source_query = None;
                self.waterfall_query = None;
                if let Some(gpu) = self.gpu.as_mut() {
                    gpu.domains.clear();
                }
                self.world_id = Some(world.id());
            }
            if self.domain_query.is_none() {
                self.domain_query = QueryState::try_new(world);
            }
            // 10B-7: query enabled shallow-water domains FIRST and early-exit when 0 exist so
            // scenes without shallow water avoid scanning terrains/exclusions/sources/waterfalls.
            let mut raw_domains = Vec::new();
            if let Some(q) = &mut self.domain_query {
                q.update_archetypes(world);
                for (entity, domain, g, vis) in q.iter_manual(world) {
                    if !domain.is_valid() || vis.is_some_and(|v| !v.get()) {
                        continue;
                    }
                    let world_from_local = g.affine();
                    let local_from_world = world_from_local.inverse();
                    if !world_from_local.is_finite() || !local_from_world.is_finite() {
                        continue;
                    }
                    raw_domains.push((
                        entity,
                        domain.sanitized(),
                        world_from_local,
                        local_from_world,
                    ));
                }
            }
            if raw_domains.is_empty() {
                self.domains.clear();
                self.visible.clear();
                return;
            }

            if self.terrain_query.is_none() {
                self.terrain_query = QueryState::try_new(world);
            }
            if self.exclusion_query.is_none() {
                self.exclusion_query = QueryState::try_new(world);
            }
            if self.source_query.is_none() {
                self.source_query = QueryState::try_new(world);
            }
            if self.waterfall_query.is_none() {
                self.waterfall_query = QueryState::try_new(world);
            }
            let preset = nara_render_core::gpu::RenderMemoryPressure::budget(world).preset;
            self.preset = Some(preset);
            let caps = shallow_preset_caps(preset);
            let origin = world
                .get_resource::<WorldOriginOffset3d>()
                .copied()
                .unwrap_or_default()
                .accumulated_offset;

            let mut terrains = Vec::new();
            if let Some(q) = &mut self.terrain_query {
                q.update_archetypes(world);
                for (t, g, vis) in q.iter_manual(world) {
                    if !t.settings.is_vista && vis.is_none_or(|v| v.get()) {
                        let xform = g.affine();
                        terrains.push((
                            t.heightfield.id(),
                            t.heightfield.generation(),
                            t.settings.render_layers,
                            t.heightfield.size() * 0.5,
                            xform,
                            affine_with_origin_f64(xform, origin),
                            t.heightfield.clone(),
                        ));
                    }
                }
            }
            let mut barriers = Vec::new();
            if let Some(q) = &mut self.exclusion_query {
                q.update_archetypes(world);
                for (vol, g, inh, vis) in q.iter_manual(world) {
                    if vol.enabled && inh.get() && *vis != Visibility::Hidden {
                        let xform = g.affine();
                        let half = vol.half_extents().unwrap_or(Vec3::ONE);
                        barriers.push((
                            *vol,
                            Vec2::new(half.x, half.z),
                            xform,
                            affine_with_origin_f64(xform, origin),
                        ));
                    }
                }
            }
            let mut raw_sources = Vec::new();
            if let Some(q) = &mut self.source_query {
                q.update_archetypes(world);
                for (entity, src, g, vis) in q.iter_manual(world) {
                    if let Some(sanitized) = src.sanitized()
                        && vis.is_none_or(|v| v.get())
                    {
                        raw_sources.push((entity, sanitized, g.translation()));
                    }
                }
            }
            raw_sources.sort_unstable_by_key(|(entity, ..)| *entity);
            let mut raw_waterfalls = Vec::new();
            if let Some(q) = &mut self.waterfall_query {
                q.update_archetypes(world);
                for (entity, wf, vis) in q.iter_manual(world) {
                    if wf.enabled && vis.is_none_or(|v| v.get()) {
                        raw_waterfalls.push((entity, wf));
                    }
                }
            }
            raw_waterfalls.sort_unstable_by_key(|(entity, _)| *entity);
            let mut waterfall_impacts = Vec::new();
            for (_, wf) in raw_waterfalls {
                for impact in wf.plunge_impacts(4) {
                    let rel = Vec3::new(
                        (impact.world_position[0] - origin[0]) as f32,
                        (impact.world_position[1] - origin[1]) as f32,
                        (impact.world_position[2] - origin[2]) as f32,
                    );
                    let match_count = raw_domains
                        .iter()
                        .filter(|(_, d, _, inv)| {
                            wf.render_layers.intersects(d.render_layers)
                                && waterfall_hits_domain_3d(
                                    inv.transform_point3(rel),
                                    d.size,
                                    impact.radius,
                                )
                        })
                        .count()
                        .max(1);
                    waterfall_impacts.push((wf.render_layers, impact, rel, match_count as f32));
                }
            }

            self.domains.clear();
            for (entity, domain, world_from_local, local_from_world) in raw_domains {
                let res = domain.resolved_resolution(caps.max_resolution);
                let domain_abs = affine_with_origin_f64(world_from_local, origin);
                let mut dom_terrain_keys = Vec::new();
                let mut dom_terrains_for_bake = Vec::new();
                for &(id, generation, layers, half_xz, xform, abs_mat, ref asset) in &terrains {
                    if layers.intersects(domain.render_layers)
                        && domain_overlaps_footprint_xz(
                            local_from_world,
                            domain.size,
                            xform,
                            half_xz,
                        )
                    {
                        dom_terrain_keys.push((id, generation, abs_mat));
                        dom_terrains_for_bake.push((xform, asset.clone()));
                    }
                }
                let mut dom_barrier_keys = Vec::new();
                let mut dom_barriers_for_bake = Vec::new();
                for &(vol, half_xz, xform, abs_mat) in &barriers {
                    if vol.render_layers.intersects(domain.render_layers)
                        && domain_overlaps_footprint_xz(
                            local_from_world,
                            domain.size,
                            xform,
                            half_xz,
                        )
                    {
                        dom_barrier_keys.push((vol, abs_mat));
                        dom_barriers_for_bake.push((vol, xform));
                    }
                }
                let bed_key = compute_bed_bake_key(
                    domain.size,
                    res,
                    domain_abs,
                    &dom_terrain_keys,
                    &dom_barrier_keys,
                );
                let mut sources = Vec::new();
                for &(_, src, world_pos) in &raw_sources {
                    if sources.len() >= MAX_SWE_SOURCES {
                        break;
                    }
                    if !src.render_layers.intersects(domain.render_layers) {
                        continue;
                    }
                    let local = local_from_world.transform_point3(world_pos);
                    let half = domain.size * 0.5 + Vec2::splat(src.radius);
                    if local.x.abs() <= half.x && local.z.abs() <= half.y {
                        let vel = local_from_world.transform_vector3(Vec3::new(
                            src.velocity_hint.x,
                            0.0,
                            src.velocity_hint.y,
                        ));
                        if vel.is_finite() {
                            sources.push(SweSourceCpu {
                                local_xz: Vec2::new(local.x, local.z),
                                radius: src.radius,
                                flow_rate_m3_s: src.flow_rate_m3_s,
                                velocity_hint: Vec2::new(vel.x, vel.z),
                                foam_injection: src.foam_injection,
                            });
                        }
                    }
                }
                for &(wf_layers, impact, rel, split_denom) in &waterfall_impacts {
                    if sources.len() >= MAX_SWE_SOURCES {
                        break;
                    }
                    if !wf_layers.intersects(domain.render_layers) {
                        continue;
                    }
                    let local = local_from_world.transform_point3(rel);
                    if waterfall_hits_domain_3d(local, domain.size, impact.radius) {
                        let vel = local_from_world.transform_vector3(impact.velocity);
                        if vel.is_finite() {
                            sources.push(SweSourceCpu {
                                local_xz: Vec2::new(local.x, local.z),
                                radius: impact.radius,
                                flow_rate_m3_s: impact.flow_rate_m3_s / split_denom,
                                velocity_hint: Vec2::new(vel.x, vel.z),
                                foam_injection: impact.strength.clamp(0.0, 4.0),
                            });
                        }
                    }
                }
                let terrain_refs: Vec<_> = dom_terrains_for_bake
                    .iter()
                    .map(|(x, a)| (*x, a.as_ref()))
                    .collect();
                let has_inflow = sources.iter().any(|s| s.flow_rate_m3_s > 0.0);
                let local_y_bounds = shallow_water_local_y_bounds(
                    &domain,
                    local_from_world,
                    &terrain_refs,
                    has_inflow,
                );
                self.domains.push(ExtractedDomain {
                    entity,
                    component: domain,
                    world_from_local,
                    local_from_world,
                    local_y_bounds,
                    bed_key,
                    resolution: res,
                    sources,
                    terrains_for_bake: dom_terrains_for_bake,
                    barriers_for_bake: dom_barriers_for_bake,
                });
            }
            self.domains.sort_unstable_by_key(|d| d.entity);
            self.domains.truncate(caps.max_domains);

            self.visible.clear();
            if self.domains.is_empty() {
                return;
            }
            for view in frames.iter().flat_map(|f| f.views()) {
                let mask = ViewVisibility::capture(world, view);
                let frustum = SurfaceFrustum::new(view);
                let mut list = Vec::new();
                for (idx, dom) in self.domains.iter().enumerate() {
                    if !mask.sees(dom.entity, dom.component.render_layers) {
                        continue;
                    }
                    let hx = dom.component.size.x * 0.5;
                    let hz = dom.component.size.y * 0.5;
                    let [min_y, max_y] = dom.local_y_bounds;
                    if frustum.as_ref().is_none_or(|f| {
                        Aabb3d::new(Vec3::new(-hx, min_y, -hz), Vec3::new(hx, max_y, hz))
                            .is_none_or(|b| f.intersects(b, dom.world_from_local, 1.0))
                    }) {
                        list.push(idx);
                    }
                }
                if !list.is_empty() {
                    self.visible.insert(view.id, list);
                }
            }
        }

        fn prepare(
            &mut self,
            gpu: &mut RenderFeature3dPrepare<'_, '_>,
            board: &mut ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            if self
                .gpu
                .as_ref()
                .is_some_and(|g| g.epoch != gpu.gpu_context().epoch())
            {
                self.gpu = None;
            }
            self.draws.clear();
            self.lighting = None;
            let view = board.attachments();
            self.reactive.remove(&view.view.id);
            let Some(indices) = self.visible.get(&view.view.id) else {
                return Ok(());
            };
            let packet = gpu.frame_packet();
            let target_key = (packet.target().logical_id(), packet.presentation_stamp());
            let (Some(color), Some(depth)) = (view.opaque_scene_color, view.opaque_depth) else {
                return Ok(());
            };
            let scene_lighting =
                gpu.scene_lighting_layout()
                    .cloned()
                    .ok_or(WgpuRenderError::InvalidTarget(
                        "ShallowWater3d scene lighting",
                    ))?;
            let caps = shallow_preset_caps(self.preset.unwrap_or(RenderBudgetPreset::Desktop));
            if self.gpu.is_none() {
                self.gpu = Some(ShallowWaterGpuState::new(
                    gpu,
                    &scene_lighting,
                    caps.budget_bytes,
                )?);
            }
            let state = self.gpu.as_mut().unwrap();
            state.budget.set_limit(caps.budget_bytes);
            self.lighting = Some(state.lighting.prepare(gpu, view, board)?);

            let origin = view.raster_origin();
            let (cloud_bounds, cloud_dir) = board
                .get::<nara_render_3d::ProjectedLightMask>()
                .copied()
                .map_or(([0.0; 4], [0.0; 4]), |cloud| {
                    (
                        cloud.relative_to(origin).uniform(),
                        (-cloud.light_direction).extend(0.0).to_array(),
                    )
                });
            let width = view.attachment_extent.width as f32;
            let height = view.attachment_extent.height as f32;
            let dt = finite(view.temporal.delta_seconds, 0.0).clamp(0.0, 0.1);
            let seconds = finite(view.temporal.time_seconds as f32, 0.0);
            let pipeline = state.surface_pipeline(gpu.device(), gpu.pipeline_cache(), view);
            let uniform_align = gpu
                .device()
                .limits()
                .min_uniform_buffer_offset_alignment
                .max(16) as usize;
            let active_entities: Vec<Entity> = self.domains.iter().map(|d| d.entity).collect();

            self.uniform_bytes.clear();
            let mut prepared_slices: Vec<(Entity, u32, u32)> = Vec::with_capacity(indices.len());

            for &idx in indices {
                let dom_in = &self.domains[idx];
                let comp = dom_in.component;
                let res = dom_in.resolution;
                let _ = state.grid(gpu, res)?;

                if state
                    .domains
                    .get(&dom_in.entity)
                    .is_some_and(|d| d.resolution != res)
                {
                    state.domains.remove(&dom_in.entity);
                }
                if !state.domains.contains_key(&dom_in.entity) {
                    let bytes = ShallowWaterDomainGpu::bytes(res);
                    state.evict_idle_for_budget(&active_entities, bytes);
                    let Some(reservation) = state.budget.reserve(bytes) else {
                        continue;
                    };
                    let created = ShallowWaterDomainGpu::new(
                        gpu,
                        &state.compute,
                        res,
                        comp.reset_revision,
                        state.frame,
                        reservation,
                    );
                    state.domains.insert(dom_in.entity, created);
                }

                // 10B-6: split-borrow `state.domains` and `&state.compute` so transient errors
                // never drop or destroy an existing resident domain.
                let compute = &state.compute;
                let dom = state
                    .domains
                    .get_mut(&dom_in.entity)
                    .expect("resident shallow-water domain");
                dom.lifecycle.touch(target_key);

                if dom.lifecycle.effective_bed_key() != Some(dom_in.bed_key) {
                    let terrain_refs: Vec<_> = dom_in
                        .terrains_for_bake
                        .iter()
                        .map(|(x, a)| (*x, a.as_ref()))
                        .collect();
                    let bed = bake_bed_4x4(
                        comp.size,
                        res,
                        dom_in.world_from_local,
                        &terrain_refs,
                        &dom_in.barriers_for_bake,
                    );
                    dom.upload_bed(gpu, &bed)?;
                    dom.lifecycle.stage_bed(target_key, dom_in.bed_key, bed);
                }

                // P1-4: dispatch compute AT MOST ONCE per frame/submission across all views,
                // keyed per target so TargetsBusy discards let surviving sibling targets re-record.
                let reseed = !dom.lifecycle.effective_initialized()
                    || dom.lifecycle.effective_reset_revision() != comp.reset_revision;
                let needs_step = !dom.lifecycle.is_stepped() && (reseed || dt > 0.0);
                if needs_step {
                    let bed_ref = dom.lifecycle.effective_bed();
                    let mut gpu_sources = Vec::with_capacity(dom_in.sources.len());
                    let mut cfl_source_hints = Vec::with_capacity(dom_in.sources.len());
                    for src in &dom_in.sources {
                        let (eff_xz, eff_r, inv_w_area) = compute_source_kernel_norm(
                            bed_ref,
                            res,
                            comp.size,
                            src.local_xz,
                            src.radius,
                        );
                        if inv_w_area <= 0.0 {
                            continue;
                        }
                        gpu_sources.push(SweSourceGpu {
                            pos_radius: [eff_xz.x, eff_xz.y, eff_r, src.flow_rate_m3_s],
                            vel_foam: [
                                src.velocity_hint.x,
                                src.velocity_hint.y,
                                src.foam_injection,
                                inv_w_area,
                            ],
                        });
                        cfl_source_hints.push((src.flow_rate_m3_s, src.velocity_hint, inv_w_area));
                    }
                    let (boundary_mode, boundary_stage) = match comp.boundary_mode {
                        ShallowWaterBoundary3d::ClosedWall => (0u32, 0.0),
                        ShallowWaterBoundary3d::OpenOutflow => (1u32, 0.0),
                        ShallowWaterBoundary3d::ConstantStage { stage_y } => {
                            (2u32, finite(stage_y, 0.0))
                        }
                    };
                    let (init_mode, init_a) = match comp.initial_fill {
                        ShallowWaterInitialFill3d::Dry => (0u32, [0.0; 4]),
                        ShallowWaterInitialFill3d::UniformStage { stage_y } => {
                            (1u32, [finite(stage_y, 0.0), 0.0, 0.0, 0.0])
                        }
                        ShallowWaterInitialFill3d::UniformDepth { depth } => {
                            (2u32, [finite(depth, 0.0).max(0.0), 0.0, 0.0, 0.0])
                        }
                        ShallowWaterInitialFill3d::DamSplit {
                            split_axis_x,
                            split_local,
                            low_stage_y,
                            high_stage_y,
                        } => (
                            3u32,
                            [
                                finite(low_stage_y, 0.0),
                                finite(high_stage_y, 1.0),
                                finite(split_local, 0.0),
                                if split_axis_x { 1.0 } else { 0.0 },
                            ],
                        ),
                    };
                    let gravity = finite(comp.gravity, 9.81).clamp(0.1, 100.0);
                    let speed_floor = compute_cfl_speed_floor(
                        bed_ref,
                        res,
                        comp.boundary_mode,
                        gravity,
                        dt,
                        &cfl_source_hints,
                    );
                    let swe_params = SweParams {
                        grid: [
                            res,
                            gpu_sources.len().min(MAX_SWE_SOURCES) as u32,
                            boundary_mode,
                            init_mode,
                        ],
                        spacing: [
                            comp.size.x / res as f32,
                            comp.size.y / res as f32,
                            gravity,
                            finite(comp.manning_n, 0.025).clamp(0.0, 1.0),
                        ],
                        timing: [
                            dt,
                            finite(comp.dry_epsilon, 0.002).clamp(1.0e-5, 0.25),
                            boundary_stage,
                            MAX_SWE_VELOCITY,
                        ],
                        init_a,
                        cfl_hint: [speed_floor, 0.0, 0.0, 0.0],
                    };
                    dom.dispatch_compute(gpu, compute, &swe_params, &gpu_sources, reseed)?;
                    dom.lifecycle
                        .stage_step(target_key, comp.reset_revision, dt > 0.0);
                }

                let mut rel_xform = Mat4::from(dom_in.world_from_local).as_dmat4();
                rel_xform.w_axis -= origin.as_dvec3().extend(0.0);
                let normal_from_local = Mat3::from(dom_in.local_from_world.matrix3).transpose();
                let dry_eps = finite(comp.dry_epsilon, 0.002).clamp(1.0e-5, 0.25);
                let render_uniform = ShallowWaterUniform {
                    relative_from_local: rel_xform.as_mat4().to_cols_array_2d(),
                    normal_from_local: padded_mat3(normal_from_local),
                    region: view.render_region(),
                    attachment: [width, height, width.recip(), height.recip()],
                    domain: [comp.size.x, comp.size.y, dry_eps, res as f32],
                    shallow_color: rgb(comp.shallow_color)
                        .extend(finite(comp.roughness, 0.14).clamp(0.045, 1.0))
                        .to_array(),
                    deep_color: rgb(comp.deep_color).extend(0.02).to_array(),
                    absorption: comp
                        .absorption
                        .map(|v| finite(v, 0.0).max(0.0))
                        .extend(seconds)
                        .to_array(),
                    foam_color: rgb(comp.foam_color).extend(0.0).to_array(),
                    sky_horizon: view.lighting.sky_horizon.to_vec3().extend(0.0).to_array(),
                    sky_zenith: view.lighting.sky_zenith.to_vec3().extend(0.0).to_array(),
                    cloud_shadow_bounds: cloud_bounds,
                    cloud_shadow_direction: cloud_dir,
                };
                let (uniform_offset, _) = push_aligned_bytes(
                    &mut self.uniform_bytes,
                    bytemuck::bytes_of(&render_uniform),
                    uniform_align,
                )?;
                prepared_slices.push((dom_in.entity, res, uniform_offset as u32));
            }

            if prepared_slices.is_empty() {
                return Ok(());
            }

            // 10B-2: upload one submission-scoped per-view uniform buffer with aligned per-draw
            // slices so multi-view main & reactive passes never clobber a shared uniform buffer.
            let (uniform_buf, uniform_id) = gpu.upload_buffer_with_allocation(
                "nara_swe_render_u",
                wgpu::BufferUsages::UNIFORM,
                &self.uniform_bytes,
            )?;
            let mut reactive_list = Vec::with_capacity(prepared_slices.len());
            let surface_layout = &state.surface_layout;
            for (entity, res, uniform_offset) in prepared_slices {
                let dom = state
                    .domains
                    .get_mut(&entity)
                    .expect("resident shallow-water domain");
                let bg = dom.surface_bind_group(
                    gpu.device(),
                    surface_layout,
                    &uniform_buf,
                    uniform_id,
                    (color, view.opaque_scene_color_residency),
                    (depth, view.opaque_depth_residency),
                );
                self.draws.push(PreparedDraw {
                    resolution: res,
                    pipeline: pipeline.clone(),
                    bindings: bg,
                    uniform_offset,
                });
                reactive_list.push(PreparedReactive {
                    entity,
                    resolution: res,
                    uniform_buf: uniform_buf.clone(),
                    uniform_id,
                    uniform_offset,
                    pipeline: None,
                    bindings: None,
                });
            }
            if !reactive_list.is_empty() {
                self.reactive.insert(view.view.id, reactive_list);
            }
            gpu.record_draw_calls(self.draws.len());
            Ok(())
        }

        fn draw(
            &mut self,
            pass: &mut wgpu::RenderPass<'_>,
            board: &mut ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            if self.draws.is_empty() {
                return Ok(());
            }
            let state = self.gpu.as_ref().expect("shallow water gpu");
            let view = board.attachments();
            let scene_lighting =
                view.scene_lighting_group
                    .ok_or(WgpuRenderError::InvalidTarget(
                        "ShallowWater3d scene lighting",
                    ))?;
            pass.insert_debug_marker("world.shallow_water.draw");
            pass.set_bind_group(3, scene_lighting, &[]);
            if let Some(lighting) = &self.lighting {
                pass.set_bind_group(1, lighting, &[]);
            }
            for draw in &self.draws {
                let grid = &state.grids[&draw.resolution];
                pass.set_pipeline(&draw.pipeline);
                pass.set_bind_group(0, &draw.bindings, &[draw.uniform_offset]);
                pass.set_index_buffer(grid.indices.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..grid.index_count, 0, 0..1);
            }
            Ok(())
        }

        fn prepare_surface_output(
            &mut self,
            output: FeatureSurfaceOutputs,
            gpu: &mut RenderFeature3dPrepare<'_, '_>,
            view: &RenderFeature3dView<'_>,
        ) -> Result<(), WgpuRenderError> {
            if output != FeatureSurfaceOutputs::ReactiveMask {
                return Ok(());
            }
            let Some(draws) = self.reactive.get_mut(&view.view.id) else {
                return Ok(());
            };
            let Some(state) = self.gpu.as_mut() else {
                return Ok(());
            };
            let clip = view.raster_relative_world_to_clip;
            let uniform = ReactiveViewUniform {
                world_to_clip: clip.to_cols_array_2d(),
                clip_to_world: clip.inverse().to_cols_array_2d(),
                forward_exposure: view.forward.extend(view.fog_uniform[3][3]).to_array(),
                sun_direction: view.lighting.sun_direction.extend(0.0).to_array(),
                sun_radiance: view.lighting.sun_radiance.to_vec3().extend(0.0).to_array(),
            };
            let (reactive_view_buf, reactive_view_id) = gpu.upload_buffer_with_allocation(
                "nara_swe_reactive_u",
                wgpu::BufferUsages::UNIFORM,
                bytemuck::bytes_of(&uniform),
            )?;
            let pipeline = state.reactive_pipeline(gpu.device(), gpu.pipeline_cache(), view);
            let reactive_layout = &state.reactive_layout;
            for draw in draws.iter_mut() {
                if let Some(dom) = state.domains.get_mut(&draw.entity) {
                    let bg = dom.reactive_bind_group(
                        gpu.device(),
                        reactive_layout,
                        &draw.uniform_buf,
                        draw.uniform_id,
                        &reactive_view_buf,
                        reactive_view_id,
                    );
                    draw.pipeline = Some(pipeline.clone());
                    draw.bindings = Some(bg);
                }
            }
            gpu.record_draw_calls(draws.len());
            Ok(())
        }

        fn draw_surface_output(
            &mut self,
            output: FeatureSurfaceOutputs,
            pass: &mut wgpu::RenderPass<'_>,
            view: &RenderFeature3dView<'_>,
        ) -> Result<(), WgpuRenderError> {
            if output != FeatureSurfaceOutputs::ReactiveMask {
                return Ok(());
            }
            let Some(draws) = self.reactive.get(&view.view.id) else {
                return Ok(());
            };
            let Some(state) = self.gpu.as_ref() else {
                return Ok(());
            };
            for draw in draws {
                if let (Some(pipeline), Some(bg)) = (&draw.pipeline, &draw.bindings) {
                    let grid = &state.grids[&draw.resolution];
                    pass.set_pipeline(pipeline);
                    pass.set_bind_group(0, bg, &[draw.uniform_offset]);
                    pass.set_index_buffer(grid.indices.slice(..), wgpu::IndexFormat::Uint32);
                    pass.draw_indexed(0..grid.index_count, 0, 0..1);
                }
            }
            Ok(())
        }

        fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
            if let Some(state) = self.gpu.as_mut() {
                let target = (frame.target().logical_id(), frame.presentation_stamp());
                let committed_frame = state.frame;
                for dom in state.domains.values_mut() {
                    dom.lifecycle
                        .finish_target(target, submitted, committed_frame);
                }
            }
        }

        fn finish_frame_extraction(&mut self, submitted: bool) {
            self.draws.clear();
            self.lighting = None;
            self.reactive.clear();
            if let Some(state) = self.gpu.as_mut() {
                state.lighting.finish_frame();
                for dom in state.domains.values_mut() {
                    dom.prune_dead_bind_groups();
                }
                if submitted {
                    state.frame = state.frame.saturating_add(1);
                    let committed_frame = state.frame;
                    for dom in state.domains.values_mut() {
                        dom.lifecycle.clear_stepped();
                    }
                    let policy = crate::GpuRetentionPolicy::TRANSIENT;
                    state.domains.retain(|entity, dom| {
                        self.domains.iter().any(|d| d.entity == *entity)
                            || !policy.expired(
                                committed_frame,
                                dom.lifecycle.effective_last_use(committed_frame),
                            )
                    });
                } else {
                    for dom in state.domains.values_mut() {
                        dom.lifecycle.discard_unsubmitted();
                    }
                }
            }
        }

        fn clear_caches(&mut self) {
            self.gpu = None;
            self.draws.clear();
            self.lighting = None;
            self.reactive.clear();
        }
    }
}

#[cfg(feature = "render")]
pub use feature::ShallowWaterFeature3d;

#[cfg(test)]
mod terrace_tests {
    use super::*;

    #[test]
    fn p1_9_stacked_terrace_waterfall_isolates_lower_pond_vertically() {
        // Upper terrace pond at y=10.0, lower terrace pond directly underneath at y=0.0.
        let impact_upper = Vec3::new(0.0, 10.0, 0.0);
        let upper_inv = Affine3A::from_translation(Vec3::new(0.0, 10.0, 0.0)).inverse();
        let lower_inv = Affine3A::from_translation(Vec3::new(0.0, 0.0, 0.0)).inverse();
        let size = Vec2::splat(16.0);
        let radius = 1.5;

        assert!(
            waterfall_hits_domain_3d(upper_inv.transform_point3(impact_upper), size, radius),
            "upper-terrace plunge must couple into upper pond"
        );
        assert!(
            !waterfall_hits_domain_3d(lower_inv.transform_point3(impact_upper), size, radius),
            "upper-terrace plunge at y=10 must NOT couple into lower pond directly beneath at y=0"
        );
    }

    #[test]
    fn dynamic_y_frustum_bounds_cover_high_mountain_canyon_and_tall_stage() {
        // Terrain ranging from y = -80 m to y = +140 m (well outside hardcoded ±32 m).
        let hf = Heightfield3dAsset::from_fn(4, 4, Vec2::splat(32.0), 1.0, |x, _| {
            if x < 0.0 { -80.0 } else { 140.0 }
        })
        .unwrap();
        let domain = ShallowWaterDomain3d {
            size: Vec2::splat(24.0),
            initial_fill: ShallowWaterInitialFill3d::UniformStage { stage_y: 165.0 },
            ..Default::default()
        };
        let [min_y, max_y] = shallow_water_local_y_bounds(
            &domain,
            Affine3A::IDENTITY,
            &[(Affine3A::IDENTITY, &hf)],
            false,
        );
        assert!(
            min_y <= -80.0,
            "canyon floor must be enclosed: min_y={min_y}"
        );
        assert!(
            max_y >= 165.0,
            "high mountain stage must be enclosed: max_y={max_y}"
        );

        // UniformDepth over flat terrain at y = 100 m via translated terrain transform.
        let flat_hf = Heightfield3dAsset::flat(3, 3, Vec2::splat(16.0), 10.0).unwrap();
        let depth_domain = ShallowWaterDomain3d {
            size: Vec2::splat(16.0),
            initial_fill: ShallowWaterInitialFill3d::UniformDepth { depth: 5.0 },
            ..Default::default()
        };
        let [d_min, d_max] = shallow_water_local_y_bounds(
            &depth_domain,
            Affine3A::IDENTITY,
            &[(Affine3A::from_translation(Vec3::Y * 90.0), &flat_hf)],
            true,
        );
        assert!(
            d_min <= 100.0 && d_max >= 105.0,
            "bounds=[{d_min}, {d_max}]"
        );
    }

    #[test]
    fn shallow_water_cpu_registry_fixed_checkpoint_restores_deterministically() {
        use nara_app::{App, FixedTime};
        use nara_asset::AssetPlugin;
        use nara_render_data_3d::WaterSurfaceQuery;
        use nara_scene::spatial::{SpatialPlugin, Transform};

        let mut app = App::new();
        app.add_plugins((AssetPlugin, SpatialPlugin, crate::World3dSimulationPlugin))
            .unwrap();
        let domain_entity = app
            .world_mut()
            .unwrap()
            .spawn((
                ShallowWaterDomain3d {
                    size: Vec2::splat(16.0),
                    resolution: 24,
                    manning_n: 0.015,
                    cpu_simulation: true,
                    boundary_mode: ShallowWaterBoundary3d::ClosedWall,
                    initial_fill: ShallowWaterInitialFill3d::DamSplit {
                        split_axis_x: true,
                        split_local: 0.0,
                        low_stage_y: 0.25,
                        high_stage_y: 1.75,
                    },
                    ..Default::default()
                },
                Transform::default(),
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
                Visibility::Visible,
            ))
            .id();

        let digest = |app: &App| -> Vec<u8> {
            let mut entities = Vec::new();
            app.fixed_checkpoint_entities(&mut entities);
            entities.sort_unstable();
            entities.dedup();
            let ordinal = |entity| entities.binary_search(&entity).ok().map(|idx| idx as u64);
            let mut out = FixedBytes::new(&ordinal);
            app.encode_fixed_checkpoints(&entities, &mut out);
            out.try_finish().unwrap()
        };

        let dt = FixedTime::DEFAULT_TIMESTEP;
        for _ in 0..5 {
            app.step_fixed(dt).unwrap();
        }
        let checkpoint = app.capture_fixed_timeline().unwrap();
        let digest_at_5 = digest(&app);
        let sample_at_5 = app
            .world()
            .resource::<HydrologyField3d>()
            .sample_water([0.5, 1.0, 0.0])
            .expect("wet sample at tick 5");
        let state_at_5 = app.world().resource::<ShallowWaterCpuRegistry>().solvers[&domain_entity]
            .2
            .state
            .clone();

        for _ in 0..10 {
            app.step_fixed(dt).unwrap();
        }
        let digest_at_15 = digest(&app);
        let state_at_15 = app.world().resource::<ShallowWaterCpuRegistry>().solvers[&domain_entity]
            .2
            .state
            .clone();
        assert_ne!(
            state_at_5, state_at_15,
            "simulation must evolve between tick 5 and tick 15"
        );
        assert_ne!(digest_at_5, digest_at_15);

        // Restore tick 5 checkpoint and verify immediate HydrologyField3d & digest parity.
        app.restore_fixed_timeline(&checkpoint).unwrap();
        assert_eq!(digest(&app), digest_at_5);
        let restored_sample = app
            .world()
            .resource::<HydrologyField3d>()
            .sample_water([0.5, 1.0, 0.0])
            .expect("synchronized HydrologyField3d immediately after restore");
        assert_eq!(restored_sample.surface_y, sample_at_5.surface_y);
        assert_eq!(restored_sample.velocity, sample_at_5.velocity);
        assert_eq!(
            app.world().resource::<ShallowWaterCpuRegistry>().solvers[&domain_entity]
                .2
                .state,
            state_at_5
        );

        // Stepping 10 more ticks must reproduce tick 15 bit-for-bit!
        for _ in 0..10 {
            app.step_fixed(dt).unwrap();
        }
        assert_eq!(digest(&app), digest_at_15);
        assert_eq!(
            app.world().resource::<ShallowWaterCpuRegistry>().solvers[&domain_entity]
                .2
                .state,
            state_at_15
        );

        // 10B-7: disabling/despawning the last CPU domain triggers early-exit cleanup of registry
        // and HydrologyField3d shallow-water snapshots.
        app.world_mut()
            .unwrap()
            .get_mut::<ShallowWaterDomain3d>(domain_entity)
            .unwrap()
            .cpu_simulation = false;
        app.step_fixed(dt).unwrap();
        assert!(
            app.world()
                .resource::<ShallowWaterCpuRegistry>()
                .solvers
                .is_empty()
        );
        assert!(
            app.world()
                .resource::<HydrologyField3d>()
                .sample_water([0.5, 1.0, 0.0])
                .is_none()
        );
    }

    #[test]
    fn partial_terrain_overlap_includes_fallback_zero_bed_in_y_bounds() {
        // Small elevated terrain at y = +50 m covering only one corner of a 32x32 domain.
        let small_hf = Heightfield3dAsset::flat(4, 4, Vec2::splat(6.0), 50.0).unwrap();
        let domain = ShallowWaterDomain3d {
            size: Vec2::splat(32.0),
            initial_fill: ShallowWaterInitialFill3d::UniformDepth { depth: 1.0 },
            ..Default::default()
        };
        let [min_y, max_y] = shallow_water_local_y_bounds(
            &domain,
            Affine3A::IDENTITY,
            &[(
                Affine3A::from_translation(Vec3::new(12.0, 0.0, 12.0)),
                &small_hf,
            )],
            false,
        );
        assert!(
            min_y <= 0.0 && max_y >= 51.0,
            "partial elevated terrain must still include fallback bed 0.0: [{min_y}, {max_y}]"
        );

        // Partial canyon terrain at y = -50 m must also include fallback bed 0.0 at the top.
        let low_hf = Heightfield3dAsset::flat(4, 4, Vec2::splat(6.0), -50.0).unwrap();
        let [l_min, l_max] = shallow_water_local_y_bounds(
            &domain,
            Affine3A::IDENTITY,
            &[(
                Affine3A::from_translation(Vec3::new(12.0, 0.0, 12.0)),
                &low_hf,
            )],
            false,
        );
        assert!(
            l_min <= -50.0 && l_max >= 1.0,
            "partial canyon terrain must include fallback bed 0.0: [{l_min}, {l_max}]"
        );

        // Full coverage terrain at y = +50 m stays tight above 0.0.
        let full_hf = Heightfield3dAsset::flat(4, 4, Vec2::splat(40.0), 50.0).unwrap();
        let [f_min, f_max] = shallow_water_local_y_bounds(
            &domain,
            Affine3A::IDENTITY,
            &[(Affine3A::IDENTITY, &full_hf)],
            false,
        );
        assert!(
            f_min >= 45.0 && f_max >= 51.0,
            "fully covering terrain keeps tight bounds: [{f_min}, {f_max}]"
        );
    }

    #[test]
    fn cpu_registry_encode_is_invariant_across_asset_ids_and_ecs_spawn_order() {
        use nara_app::{App, FixedTime};
        use nara_asset::AssetPlugin;
        use nara_render_data_3d::{WaterExclusionShape3d, WaterfallCrestPoint3d};
        use nara_scene::spatial::{SpatialPlugin, Transform};

        let run_world = |reverse_spawns: bool| -> Vec<u8> {
            let mut app = App::new();
            app.add_plugins((AssetPlugin, SpatialPlugin, crate::World3dSimulationPlugin))
                .unwrap();
            // Fresh Heightfield3dAsset each call gets a distinct monotonic process-local id().
            let hf_a = Heightfield3dAsset::flat(4, 4, Vec2::splat(10.0), 0.3).unwrap();
            let hf_b = Heightfield3dAsset::flat(4, 4, Vec2::splat(10.0), 0.6).unwrap();
            let w = app.world_mut().unwrap();
            w.spawn((
                ShallowWaterDomain3d {
                    size: Vec2::splat(16.0),
                    resolution: 16,
                    cpu_simulation: true,
                    initial_fill: ShallowWaterInitialFill3d::UniformStage { stage_y: 1.5 },
                    ..Default::default()
                },
                Transform::default(),
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
                Visibility::Visible,
            ));
            let spawn_t_a = |w: &mut World, hf: Heightfield3dAsset| {
                let t = Transform::from_xyz(-3.0, 0.0, 0.0);
                w.spawn((
                    Terrain3d::new(hf),
                    t,
                    GlobalTransform::from_transform(t),
                    InheritedVisibility::VISIBLE,
                    Visibility::Visible,
                ));
            };
            let spawn_t_b = |w: &mut World, hf: Heightfield3dAsset| {
                let t = Transform::from_xyz(3.0, 0.0, 0.0);
                w.spawn((
                    Terrain3d::new(hf),
                    t,
                    GlobalTransform::from_transform(t),
                    InheritedVisibility::VISIBLE,
                    Visibility::Visible,
                ));
            };
            let spawn_barriers = |w: &mut World, rev: bool| {
                let tb1 = Transform::from_xyz(4.0, 0.5, 4.0);
                let b1 = (
                    WaterExclusion3d {
                        shape: WaterExclusionShape3d::Box {
                            half_extents: Vec3::splat(1.0),
                        },
                        ..Default::default()
                    },
                    tb1,
                    GlobalTransform::from_transform(tb1),
                    InheritedVisibility::VISIBLE,
                    Visibility::Visible,
                );
                let tb2 = Transform::from_xyz(-4.0, 0.5, -4.0);
                let b2 = (
                    WaterExclusion3d {
                        shape: WaterExclusionShape3d::Cylinder {
                            radius: 1.0,
                            half_height: 1.0,
                        },
                        ..Default::default()
                    },
                    tb2,
                    GlobalTransform::from_transform(tb2),
                    InheritedVisibility::VISIBLE,
                    Visibility::Visible,
                );
                if rev {
                    w.spawn(b2);
                    w.spawn(b1);
                } else {
                    w.spawn(b1);
                    w.spawn(b2);
                }
            };
            if reverse_spawns {
                spawn_t_b(w, hf_b);
                spawn_t_a(w, hf_a);
            } else {
                spawn_t_a(w, hf_a);
                spawn_t_b(w, hf_b);
            }
            spawn_barriers(w, reverse_spawns);
            w.spawn((
                ShallowWaterSource3d {
                    radius: 1.5,
                    flow_rate_m3_s: 2.0,
                    ..Default::default()
                },
                Transform::from_xyz(0.0, 0.0, 0.0),
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
                Visibility::Visible,
            ));
            w.spawn((
                Waterfall3d {
                    crest: vec![
                        WaterfallCrestPoint3d {
                            position: Vec3::new(-1.0, 3.0, 0.0),
                            launch_direction: Vec3::Z,
                            launch_speed: 2.0,
                            sheet_thickness: 0.25,
                            plunge_y: 0.0,
                        },
                        WaterfallCrestPoint3d {
                            position: Vec3::new(1.0, 3.0, 0.0),
                            launch_direction: Vec3::Z,
                            launch_speed: 2.0,
                            sheet_thickness: 0.25,
                            plunge_y: 0.0,
                        },
                    ],
                    ..Default::default()
                },
                InheritedVisibility::VISIBLE,
                Visibility::Visible,
            ));

            let dt = FixedTime::DEFAULT_TIMESTEP;
            for _ in 0..4 {
                app.step_fixed(dt).unwrap();
            }
            let mut entities = Vec::new();
            app.fixed_checkpoint_entities(&mut entities);
            entities.sort_unstable();
            entities.dedup();
            let ordinal = |entity| entities.binary_search(&entity).ok().map(|idx| idx as u64);
            let mut out = FixedBytes::new(&ordinal);
            app.encode_fixed_checkpoints(&entities, &mut out);
            out.try_finish().unwrap()
        };

        assert_eq!(
            run_world(false),
            run_world(true),
            "ShallowWaterCpuRegistry::encode must not leak process-local asset IDs or ECS order"
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn extract_always_retains_terrains_and_barriers_for_bed_bake_after_clear_caches() {
        use nara_core::Mat4;
        use nara_render_3d::RenderFeature3d;
        use nara_render_data_3d::WaterExclusionShape3d;
        use nara_scene::spatial::Transform;

        let mut world = World::new();
        let cam = world.spawn_empty().id();
        let hf = Heightfield3dAsset::flat(4, 4, Vec2::splat(24.0), 3.5).unwrap();
        world.spawn((
            Terrain3d::new(hf),
            Transform::default(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
            Visibility::Visible,
        ));
        world.spawn((
            WaterExclusion3d {
                shape: WaterExclusionShape3d::Box {
                    half_extents: Vec3::splat(1.0),
                },
                ..Default::default()
            },
            Transform::default(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
            Visibility::Visible,
        ));
        let dom = world
            .spawn((
                ShallowWaterDomain3d {
                    size: Vec2::splat(16.0),
                    resolution: 16,
                    ..Default::default()
                },
                Transform::default(),
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
                Visibility::Visible,
            ))
            .id();
        let frame = crate::gpu::test_frame(
            &world,
            [(cam, nara_core::ViewMapping3d::new(Mat4::IDENTITY).unwrap())],
        );
        let mut feature = ShallowWaterFeature3d::default();
        feature.extract(&world, &[&frame]);
        assert_eq!(feature.extracted_bake_inputs_len(dom), Some((1, 1)));
        feature.clear_caches();
        feature.extract(&world, &[&frame]);
        assert_eq!(
            feature.extracted_bake_inputs_len(dom),
            Some((1, 1)),
            "extract must always populate terrains_for_bake and barriers_for_bake"
        );
    }
}
