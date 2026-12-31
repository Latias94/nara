//! Cooked effect publication. Validate the whole replacement before touching any child.
use crate::*;
use nara_app::{App, PluginError};
use nara_asset::{
    AssetAppExt, AssetLoadContext, AssetLoader, AssetResolutionState, AssetResolver, AssetServer,
    AssetSlot, NpakEntryKind, RuntimeAssetMode, vfx::*,
};
use nara_core::{Vec2, Vec3};
use nara_ecs::{
    ChildOf, Component, Entity, World,
    bevy_ecs::query::{Or, With},
};
use nara_scene::components::VfxEffect3dSource;
use std::collections::BTreeMap;
#[derive(Default)]
pub struct VfxEffect3dLoader;
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("VFX effects require cooked NVFX data")]
    Source,
    #[error(transparent)]
    Invalid(#[from] VfxEffect3dError),
    #[error(transparent)]
    Dependency(#[from] nara_asset::AssetError),
}
impl AssetLoader for VfxEffect3dLoader {
    type Asset = VfxEffect3dAsset;
    type Error = LoadError;
    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::VfxEffect3d)
    }
    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, LoadError> {
        if !matches!(context.mode(), RuntimeAssetMode::Cooked) {
            return Err(LoadError::Source);
        }
        let asset = VfxEffect3dAsset::from_cooked(bytes)?;
        for (product, kind) in asset.dependencies() {
            if product == context.reference() {
                return Err(VfxEffect3dError::Invalid("self dependency").into());
            }
            context.depend_on_product(product, kind)?;
        }
        Ok(asset)
    }
}
pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    if !app
        .world()
        .get_resource::<AssetServer>()
        .is_some_and(|s| s.loader_registry().contains::<VfxEffect3dAsset>())
    {
        app.register_asset_loader(VfxEffect3dLoader)?;
    }
    Ok(())
}
/// Published NVFX v1 instance. Source overrides must name a declared Float
/// parameter bound to `spawn_rate` or `<emitter>.spawn_rate`. Local declarations
/// take precedence. An unbound override rejects the whole candidate.
#[derive(Component, Debug)]
pub struct VfxEffect3dInstance {
    emitters: Vec<Entity>,
    pub parameters: BTreeMap<String, VfxParameterValue3d>,
    pub digest: [u8; 32],
    source: VfxEffect3dSource,
    definition: VfxEffect3dDescriptor,
}
impl VfxEffect3dInstance {
    /// Child entities in cooked declaration order.
    pub fn emitters(&self) -> &[Entity] {
        &self.emitters
    }

    /// Looks up a live child by cooked name, independent of declaration order.
    pub fn emitter_by_name(&self, name: &str) -> Option<Entity> {
        let index = self
            .definition
            .emitters
            .iter()
            .position(|def| def.name == name)?;
        self.emitters.get(index).copied()
    }
}
#[derive(Debug)]
enum InvalidGpuChild {
    Parent,
    Simulation,
    Rendering,
}
fn gpu_child(
    world: &World,
    e: Entity,
    owner: Entity,
    definition: &VfxEmitterDef3d,
) -> Result<(), InvalidGpuChild> {
    if world.get::<ChildOf>(e).is_none_or(|p| p.parent() != owner) {
        return Err(InvalidGpuChild::Parent);
    }
    if world.get::<BurstCursor>(e).is_none()
        || world.get::<GpuParticleEmitter3d>(e).is_none()
        || world.get::<GpuParticlePlayback>(e).is_none()
        || world
            .get::<nara_render_data_3d::gpu_particles3d::GpuParticleSpawnClock>(e)
            .is_none()
    {
        return Err(InvalidGpuChild::Simulation);
    }
    if world
        .get::<nara_scene::spatial::GlobalTransform>(e)
        .is_none()
        || world.get::<nara_scene::spatial::Transform>(e).is_none()
        || world.get::<VfxLighting3d>(e).is_none()
        || world.get::<crate::VfxBlend3d>(e).is_none()
        || world.get::<ParticleInteractions3d>(e).is_none()
        || definition.trail.is_some() != world.get::<GpuParticleTrail3d>(e).is_some()
    {
        return Err(InvalidGpuChild::Rendering);
    }
    Ok(())
}
#[derive(Component, Clone, Copy)]
#[cfg_attr(not(feature = "wgpu"), allow(dead_code))]
pub(crate) struct Family {
    pub owner: Entity,
    pub index: u32,
    pub budgets: VfxEffectBudgets3d,
    pub seed: u64,
    pub stream: Entity,
    pub cone: Option<Vec2>,
    pub analytical: bool,
    pub depth: bool,
    pub radius: f32,
    pub ribbon_only: bool,
}
fn parameters(
    d: &VfxEffect3dDescriptor,
    s: &VfxEffect3dSource,
) -> Option<BTreeMap<String, VfxParameterValue3d>> {
    let mut values: BTreeMap<_, _> = d
        .parameters
        .iter()
        .map(|p| (p.name.clone(), p.default))
        .collect();
    for (k, v) in &s.parameter_overrides {
        // NVFX v1 expressions are baked. Only declared Float rates have a live
        // binding, with per-emitter declarations taking precedence over the global one.
        if !matches!(v, VfxParameterValue3d::Float { .. })
            || !d.emitters.iter().any(|def| {
                let local = format!("{}.spawn_rate", def.name);
                k == &local || (k == "spawn_rate" && !values.contains_key(&local))
            })
        {
            return None;
        }
        let dst = values.get_mut(k)?;
        if !v.is_finite() || std::mem::discriminant(dst) != std::mem::discriminant(v) {
            return None;
        }
        *dst = *v;
    }
    Some(values)
}
// Schedules are sorted once at hydration. Both clocks use the same half-open
// interval, including the zero-time burst only on a fresh CPU stream.
pub(crate) fn due(bursts: &[VfxBurst3d], from: f64, to: f64, initial: bool) -> u32 {
    if !from.is_finite() || !to.is_finite() || to <= from {
        return 0;
    }
    let start = if initial && from == 0. {
        0
    } else {
        bursts.partition_point(|b| f64::from(b.time) <= from)
    };
    let end = bursts.partition_point(|b| f64::from(b.time) <= to);
    bursts[start..end]
        .iter()
        .fold(0u32, |sum, b| sum.saturating_add(b.count))
}

#[derive(Component, Default)]
pub(crate) struct BurstCursor {
    generation: std::sync::Weak<()>,
    through: f64,
}
impl BurstCursor {
    fn advance(&mut self, generation: &std::sync::Arc<()>, bursts: &[VfxBurst3d], end: f64) -> u32 {
        if self.generation.as_ptr() != std::sync::Arc::as_ptr(generation) {
            self.generation = std::sync::Arc::downgrade(generation);
            self.through = 0.;
        }
        let count = due(bursts, self.through, end, false);
        if end.is_finite() {
            self.through = self.through.max(end);
        }
        count
    }
}
pub(crate) fn gpu_bursts(
    instances: nara_ecs::Query<&VfxEffect3dInstance>,
    mut emitters: nara_ecs::Query<(
        Entity,
        &Family,
        &GpuParticlePlayback,
        &mut BurstCursor,
        &GpuParticleEmitter3d,
        &mut nara_render_data_3d::gpu_particles3d::GpuParticleSpawnClock,
    )>,
) {
    for (entity, family, playback, mut cursor, emitter, mut clock) in &mut emitters {
        if clock.delta_seconds <= 0. {
            continue;
        }
        let Ok(instance) = instances.get(family.owner) else {
            continue;
        };
        let index = family.index as usize;
        let Some(def) = instance.definition.emitters.get(index) else {
            continue;
        };
        if instance.emitters.get(index) != Some(&entity) {
            continue;
        }
        let bursts = &def.bursts;
        let end = clock.elapsed_seconds;
        let count = cursor
            .advance(
                playback.generation(nara_render_data::GpuParticleDimension::ThreeD),
                bursts,
                end,
            )
            .min(emitter.capacity().saturating_sub(clock.current));
        clock.current += count;
        clock.total = clock.total.wrapping_add(count);
    }
}

pub(crate) type EffectQuery = nara_ecs::CachedQuery<
    Entity,
    Or<(
        With<VfxEffect3dSource>,
        With<VfxEffect3dInstance>,
        With<Family>,
    )>,
>;
fn despawn_child(world: &mut World, owner: Entity, child: Entity) {
    if child != owner
        && world
            .get::<Family>(child)
            .is_some_and(|family| family.owner == owner)
    {
        world.despawn(child);
    }
}

pub(crate) fn sync(
    world: &mut World,
    owners: &mut Vec<Entity>,
    query: &mut Option<EffectQuery>,
    meshes: &mut nara_asset::AssetSnapshots<nara_asset::model::MeshAsset>,
) {
    owners.clear();
    owners.extend(
        query
            .get_or_insert_with(|| EffectQuery::new_in(world))
            .iter(world),
    );
    // The public instance can be removed independently of its source and children.
    owners.retain(|&e| {
        if let Some(family) = world.get::<Family>(e)
            && family.owner != e
        {
            if world
                .get::<VfxEffect3dInstance>(family.owner)
                .and_then(|i| i.emitters.get(family.index as usize))
                != Some(&e)
            {
                despawn_child(world, family.owner, e);
            }
            return false;
        }
        true
    });
    'owner: for &owner in owners.iter() {
        let Some(source) = world.get::<VfxEffect3dSource>(owner) else {
            if let Some(old) = world.entity_mut(owner).take::<VfxEffect3dInstance>() {
                for e in old.emitters {
                    despawn_child(world, owner, e);
                }
            }
            continue;
        };
        let slot = AssetSlot::<VfxEffect3dAsset>::product(source.effect);
        let Some(asset) = AssetResolver::resolve(world, Some(&slot)).value else {
            let _ = AssetResolver::request(world, &slot);
            continue;
        };
        let digest = asset.payload_digest();
        let d = asset.descriptor();
        let old = world.get::<VfxEffect3dInstance>(owner);
        let intact = old.is_some_and(|i| {
            i.emitters.len() == i.definition.emitters.len()
                && i.emitters.iter().enumerate().all(|(idx, &e)| {
                    world
                        .get::<Family>(e)
                        .is_some_and(|f| e != owner && f.owner == owner && f.index == idx as u32)
                        && match i.definition.policy {
                            VfxSimulationPolicy3d::CpuFixedDeterministic => {
                                world.get::<ParticleEmitter3d>(e).is_some()
                            }
                            VfxSimulationPolicy3d::GpuVisual => {
                                gpu_child(world, e, owner, &i.definition.emitters[idx]).is_ok()
                            }
                        }
                })
        });
        let mut mesh_current = |e: Entity, def: &VfxEmitterDef3d| {
            if d.policy != VfxSimulationPolicy3d::CpuFixedDeterministic
                || def.renderer != VfxRendererKind3d::Mesh
            {
                return true;
            }
            let Some(ParticleShape3d::Mesh(live)) =
                world.get::<ParticleEmitter3d>(e).map(|p| &p.settings.shape)
            else {
                return false;
            };
            def.mesh
                .and_then(|m| meshes.resolve(world, &AssetSlot::product(m)))
                .is_some_and(|next| std::sync::Arc::ptr_eq(live, &next))
        };
        if intact
            && old.is_some_and(|i| {
                i.digest == digest
                    && &i.source == source
                    && i.emitters
                        .iter()
                        .zip(&d.emitters)
                        .all(|(&e, def)| mesh_current(e, def))
            })
        {
            continue;
        }
        let Some(parameters) = parameters(d, source) else {
            continue;
        };
        let reuse = intact
            && old.is_some_and(|i| {
                i.source.effect == source.effect
                    && i.definition.policy == d.policy
                    && i.definition.emitters.len() == d.emitters.len()
                    && i.definition.emitters.iter().zip(&d.emitters).all(|(a, b)| {
                        a.name == b.name && a.capacity == b.capacity && a.renderer == b.renderer
                    })
            });
        let source = source.clone();
        let mut definition = d.clone();
        // Resolve all renderer dependencies before modifying the live hierarchy. A pending
        // dependency keeps the complete previous effect in place.
        let mut shapes = Vec::new();
        let mut ready = true;
        for def in &mut definition.emitters {
            if match def.renderer {
                VfxRendererKind3d::Mesh => def.mesh.is_none(),
                VfxRendererKind3d::Atlas => def.texture.is_none(),
                VfxRendererKind3d::Ribbon => {
                    def.trail.is_none() || definition.policy != VfxSimulationPolicy3d::GpuVisual
                }
                VfxRendererKind3d::Billboard => false,
            } {
                continue 'owner;
            }
            def.bursts
                .sort_unstable_by(|a, b| a.time.total_cmp(&b.time));
            if let Some(product) = def.texture {
                let slot = AssetSlot::<nara_asset::image::ImageAsset>::product(product);
                if AssetResolver::resolve(world, Some(&slot)).state != AssetResolutionState::Ready {
                    let _ = AssetResolver::request(world, &slot);
                    ready = false;
                }
            }
            if definition.policy == VfxSimulationPolicy3d::GpuVisual {
                if let Some(product) = def.mesh {
                    let slot = AssetSlot::<nara_asset::model::MeshAsset>::product(product);
                    let resolved = AssetResolver::resolve(world, Some(&slot));
                    match resolved
                        .value
                        .filter(|_| resolved.state == AssetResolutionState::Ready)
                    {
                        None => {
                            let _ = AssetResolver::request(world, &slot);
                            ready = false;
                        }
                        Some(mesh) => {
                            ready &= mesh.topology()
                                == nara_asset::model::MeshTopology::TriangleList
                                && !mesh.indices().is_empty()
                        }
                    }
                }
            } else {
                let shape = if def.renderer == VfxRendererKind3d::Mesh {
                    let Some(product) = def.mesh else {
                        continue 'owner;
                    };
                    let slot = AssetSlot::product(product);
                    let Some(mesh) = meshes.resolve(world, &slot).filter(|_| {
                        AssetResolver::resolve(world, Some(&slot)).state
                            == AssetResolutionState::Ready
                    }) else {
                        let _ = AssetResolver::request(world, &slot);
                        continue 'owner;
                    };
                    ParticleShape3d::Mesh(mesh)
                } else {
                    ParticleShape3d::CameraFacing
                };
                shapes.push(shape);
            }
        }
        if !ready {
            continue;
        }
        let seed = source.seed_override.unwrap_or(0);
        let mut emitters = world
            .entity_mut(owner)
            .take::<VfxEffect3dInstance>()
            .map(|old| old.emitters)
            .unwrap_or_default();
        if !reuse {
            for e in emitters.drain(..) {
                despawn_child(world, owner, e);
            }
        }
        for (idx, def) in definition.emitters.iter().enumerate() {
            let e = if reuse {
                emitters[idx]
            } else {
                let e = world.spawn(ChildOf(owner)).id();
                emitters.push(e);
                e
            };
            let mut child = world.entity_mut(e);
            let extent = Vec3::from_array(def.shape_extents);
            let gravity = Vec3::from_array(def.gravity) + Vec3::from_array(def.wind);
            let rate = match parameters
                .get(&format!("{}.spawn_rate", def.name))
                .or_else(|| parameters.get("spawn_rate"))
            {
                Some(VfxParameterValue3d::Float { value }) => value.max(0.),
                _ => def.spawn_rate,
            };
            let velocity = Vec3::Y * ((def.speed[0] + def.speed[1]) * 0.5);
            let spread = Vec3::Y * ((def.speed[1] - def.speed[0]) * 0.5);
            let blend = if def.blend == nara_asset::VfxBlend3d::Alpha {
                VfxBlendMode::Alpha
            } else {
                VfxBlendMode::Additive
            };
            let burst = def
                .bursts
                .iter()
                .filter(|b| b.time == 0.)
                .fold(0u32, |n, b| n.saturating_add(b.count));
            child.insert((
                Family {
                    owner,
                    index: idx as u32,
                    budgets: definition.budgets,
                    seed,
                    stream: emitters[0],
                    cone: (def.shape == VfxShape3d::Cone).then_some(Vec2::new(extent.x, extent.y)),
                    depth: def.collision.depth,
                    analytical: def.collision.analytical,
                    radius: def.collision.radius,
                    ribbon_only: def.renderer == VfxRendererKind3d::Ribbon,
                },
                VfxLighting3d {
                    lit: def.lit,
                    reactive: false,
                },
                crate::VfxBlend3d(blend),
            ));
            match definition.policy {
                VfxSimulationPolicy3d::CpuFixedDeterministic => {
                    if !reuse {
                        child.insert(ParticleEmitter3d::default());
                    }
                    let mut p = child.entry::<ParticleEmitter3d>().or_default().into_mut();
                    p.clock = ParticleClockPolicy3d::FixedDeterministic;
                    p.configure_births(def);
                    p.settings = ParticleSettings3d {
                        shape: shapes[idx].clone(),
                        rate,
                        gravity,
                        velocity,
                        velocity_spread: spread,
                        drag: def.drag,
                        lifetime: def.lifetime[1],
                        max_particles: def.capacity as usize,
                        texture: def.texture.map(Into::into),
                        soft_depth: def.soft_depth,
                        seed,
                        ..Default::default()
                    };
                    p.emission_shape = match def.shape {
                        VfxShape3d::Sphere => EmissionShape3d::Sphere {
                            radius: extent.x,
                            surface_only: false,
                        },
                        VfxShape3d::Box => EmissionShape3d::Box {
                            half_extents: extent,
                        },
                        VfxShape3d::Ring => EmissionShape3d::Ring {
                            inner_radius: extent.x,
                            outer_radius: extent.y,
                        },
                        VfxShape3d::Cone => EmissionShape3d::Cone {
                            radius: extent.x,
                            angle: extent.y,
                        },
                        _ => EmissionShape3d::Point,
                    };
                    p.flipbook = Some((def.atlas_grid[0], def.atlas_grid[1]));
                    if source.playing {
                        p.resume()
                    } else {
                        p.pause()
                    }
                }
                VfxSimulationPolicy3d::GpuVisual => {
                    child.entry::<BurstCursor>().or_default();
                    let mut gpu = GpuParticleEmitter3d {
                        max_particles: def.capacity,
                        spawn_rate: rate,
                        initial_burst: burst,
                        lifetime_range: Vec2::from_array(def.lifetime),
                        initial_velocity: velocity,
                        velocity_spread: spread,
                        gravity,
                        drag: def.drag,
                        atlas_texture: def.texture,
                        mesh: def.mesh,
                        soft_depth: def.soft_depth,
                        blend,
                        restitution: def.collision.restitution,
                        collision_friction: def.collision.friction,
                        ..Default::default()
                    };
                    gpu.world_interaction.collide_terrain_field = def.collision.terrain;
                    gpu.spawn_shape = match def.shape {
                        VfxShape3d::Box => GpuParticleSpawnShape3d::Box {
                            half_extents: extent,
                        },
                        VfxShape3d::Sphere => GpuParticleSpawnShape3d::Sphere { radius: extent.x },
                        VfxShape3d::Ring => GpuParticleSpawnShape3d::Ring {
                            inner_radius: extent.x.min(extent.y),
                            outer_radius: extent.x.max(extent.y),
                        },
                        _ => GpuParticleSpawnShape3d::Point,
                    };
                    gpu.renderer = match def.renderer {
                        VfxRendererKind3d::Mesh => GpuParticleRenderer3d::Mesh,
                        VfxRendererKind3d::Atlas => GpuParticleRenderer3d::Atlas {
                            columns: def.atlas_grid[0],
                            rows: def.atlas_grid[1],
                            random_frame: false,
                            frame_rate: (def.atlas_grid[0] * def.atlas_grid[1]) as f32
                                / def.lifetime[1],
                        },
                        _ => GpuParticleRenderer3d::Billboard,
                    };
                    if let Some(mut live) = child.get_mut::<GpuParticleEmitter3d>() {
                        *live = gpu;
                    } else {
                        child.insert(gpu);
                    }
                    child.insert(ParticleInteractions3d {
                        sub_emitters: def
                            .sub_emitters
                            .iter()
                            .map(|r| SubEmitterRule3d {
                                emitter: r.emitter,
                                spawn_count: r.spawn_count,
                                cooldown: r.cooldown,
                                trigger: match r.trigger {
                                    VfxSubEmitterTrigger3d::OnDeath => SubEmitterTrigger3d::OnDeath,
                                    VfxSubEmitterTrigger3d::OnCollision => {
                                        SubEmitterTrigger3d::OnCollision
                                    }
                                },
                            })
                            .collect(),
                        ..Default::default()
                    });
                    if let Some(t) = def.trail {
                        child.insert(GpuParticleTrail3d {
                            max_trails: t.max_trails,
                            samples_per_trail: t.samples_per_trail,
                            lifetime: t.lifetime,
                            width: t.width,
                            ..Default::default()
                        });
                    } else {
                        child.remove::<GpuParticleTrail3d>();
                    }
                    let mut playback = child.entry::<GpuParticlePlayback>().or_default().into_mut();
                    if source.playing {
                        playback.play()
                    } else {
                        playback.pause()
                    }
                }
            }
        }
        world.entity_mut(owner).insert(VfxEffect3dInstance {
            emitters,
            parameters,
            digest,
            source,
            definition,
        });
    }
}

#[cfg(test)]
#[test]
fn corrupt_references_never_delete_the_owner_or_foreign_entities() {
    use nara_asset::AssetProductRef;
    let mut world = World::new();
    let owner = world.spawn_empty().id();
    let foreign = world.spawn_empty().id();
    let orphan = world
        .spawn(Family {
            owner,
            index: 0,
            budgets: Default::default(),
            seed: 0,
            stream: owner,
            cone: None,
            analytical: false,
            depth: false,
            radius: 0.,
            ribbon_only: false,
        })
        .id();
    let source = VfxEffect3dSource {
        effect: AssetProductRef::primary("0193f601-2100-7000-8000-000000000001".parse().unwrap()),
        playing: true,
        seed_override: None,
        parameter_overrides: Default::default(),
    };
    world.entity_mut(owner).insert(VfxEffect3dInstance {
        emitters: vec![owner, foreign],
        parameters: Default::default(),
        digest: [0; 32],
        source,
        definition: Default::default(),
    });
    sync(
        &mut world,
        &mut Vec::new(),
        &mut None,
        &mut Default::default(),
    );
    assert!(world.get_entity(owner).is_ok() && world.get_entity(foreign).is_ok());
    assert!(world.get_entity(orphan).is_err());
    assert!(world.get::<VfxEffect3dInstance>(owner).is_none());
}

#[test]
fn burst_cursor_uses_exact_authored_time_and_resets_only_on_restart() {
    let bursts = [
        VfxBurst3d { time: 0., count: 9 },
        VfxBurst3d {
            time: 0.1,
            count: 7,
        },
    ];
    let t = f64::from(bursts[1].time);
    let generation = std::sync::Arc::new(());
    let mut cursor = BurstCursor::default();
    assert_eq!(cursor.advance(&generation, &bursts, t.next_down()), 0);
    assert_eq!(cursor.advance(&generation, &bursts, t), 7);
    assert_eq!(cursor.advance(&generation, &bursts, t.next_down()), 0);
    assert_eq!(cursor.advance(&generation, &bursts, t.next_up()), 0);
    assert_eq!(cursor.advance(&std::sync::Arc::new(()), &bursts, t), 7);
}
