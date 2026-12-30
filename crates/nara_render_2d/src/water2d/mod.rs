//! Interactive side-view water. Install `Water2dPlugin` and `Mesh2dPlugin`, then
//! spawn a `BackBufferCopy2d` before the water in painter order. A bare surface
//! gets the stock material and an indexed mesh at z = 1. Custom materials and
//! instance properties are preserved. Dimensions, impulses and heights are local.
#![forbid(unsafe_code)]

mod simulation;
pub use simulation::WaterSurface2dState;

use crate::{
    BackBufferSprite2d,
    material::{ShaderMaterial2d, Water2dParams, water_2d},
    mesh2d::{Mesh2d, Mesh2dAsset, Mesh2dVertex},
};
use nara_app::{
    App, CoreStage, FixedSimSet, FixedTime, FixedUpdateSet, Plugin, PluginCategory,
    PluginDeclaration, PluginError, PluginId, RealTime, SimClock, VirtualTime,
};
use nara_asset::{Assets, Handle, allocate_anonymous_handle};
use nara_core::{Color, Vec2};
use nara_ecs::{
    BevyError, Commands, Component, DetectChanges, Entity, IntoScheduleConfigs, Message,
    MessageCursor, Messages, Query, Ref, Res, ResMut, Resource, SystemSet,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
};
#[cfg(feature = "sprite-render")]
use nara_render_core::{ExtractedViews, ViewMapping2d, runtime_integration::RenderExtractSet};
use nara_scene::spatial::{SpatialConsumerSet, Transform};
#[cfg(feature = "sprite-render")]
use {crate::RenderLayers, nara_core::Affine2, nara_scene::spatial::GlobalTransform};

/// A horizontally centered pool with its rest line at local y = 0.
#[derive(Debug, Clone, Copy, PartialEq, Component)]
#[require(Transform, WaterSurface2dState, BackBufferSprite2d)]
#[component(on_add = initialize, on_remove = remove)]
pub struct WaterSurface2d {
    pub width: f32,
    pub depth: f32,
    /// Changing the number of columns resets the waves.
    pub columns: u16,
    pub tension: f32,
    pub damping: f32,
    /// Neighbor coupling in [0, 1].
    pub spread: f32,
    pub wave_passes: u8,
    pub max_displacement: f32,
    pub shallow_color: Color,
    pub deep_color: Color,
    pub foam_color: Color,
    pub refraction_strength: f32,
    pub reflection_strength: f32,
    pub caustics_strength: f32,
    pub foam_thickness: f32,
    pub wave_freq: f32,
    pub clock: SimClock,
    /// Disabled pools freeze in place and ignore splash messages.
    pub enabled: bool,
}

fn finite_range(value: f32, min: f32, max: f32) -> f32 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        min
    }
}

impl Default for WaterSurface2d {
    fn default() -> Self {
        Self::new(16., 4.)
    }
}

impl WaterSurface2d {
    pub fn new(width: f32, depth: f32) -> Self {
        let p = Water2dParams::default();
        Self {
            width,
            depth,
            columns: 64,
            tension: 180.,
            damping: 4.,
            spread: 0.25,
            wave_passes: 4,
            max_displacement: depth * 0.45,
            shallow_color: p.shallow_color,
            deep_color: p.deep_color,
            foam_color: p.foam_color,
            refraction_strength: p.refraction_strength,
            reflection_strength: p.reflection_strength,
            caustics_strength: p.caustics_strength,
            foam_thickness: p.foam_thickness,
            wave_freq: p.wave_freq,
            clock: SimClock::Virtual,
            enabled: true,
        }
    }

    fn width(&self) -> f32 {
        finite_range(self.width, 1e-6, 1e15)
    }
    fn depth(&self) -> f32 {
        finite_range(self.depth, 1e-6, 1e15)
    }
    fn limit(&self) -> f32 {
        finite_range(self.max_displacement, 0., self.depth() * 0.999)
    }

    fn params(&self, phase: f32) -> Water2dParams {
        Water2dParams {
            shallow_color: self.shallow_color,
            deep_color: self.deep_color,
            foam_color: self.foam_color,
            refraction_strength: self.refraction_strength,
            reflection_strength: self.reflection_strength,
            caustics_strength: self.caustics_strength,
            foam_thickness: self.foam_thickness,
            wave_freq: self.wave_freq,
            phase,
            ..Default::default()
        }
    }
}

#[derive(Message, Clone, Copy, Debug)]
pub struct WaterSplash2d {
    pub entity: Entity,
    pub local_x: f32,
    pub velocity: f32,
    pub radius: f32,
}

#[derive(Component)]
struct WaterMesh {
    handle: Handle<Mesh2dAsset>,
    generated_material: bool,
}

fn initialize(mut world: DeferredWorld, ctx: HookContext) {
    if let Some(surface) = world.get::<WaterSurface2d>(ctx.entity).copied()
        && let Some(mut state) = world.get_mut::<WaterSurface2dState>(ctx.entity)
    {
        state.configure(&surface);
    }
}

fn remove(mut world: DeferredWorld, ctx: HookContext) {
    if let Some(mut state) = world.get_mut::<WaterSurface2dState>(ctx.entity) {
        state.reset();
    }
    let Some(slot) = world.get::<WaterMesh>(ctx.entity) else {
        return;
    };
    let handle = slot.handle;
    let mesh = world
        .get::<Mesh2d>(ctx.entity)
        .is_some_and(|m| m.mesh == handle);
    let material = slot.generated_material
        && world
            .get::<ShaderMaterial2d>(ctx.entity)
            .is_some_and(ShaderMaterial2d::is_water);
    if let Some(mut assets) = world.get_resource_mut::<Assets<Mesh2dAsset>>() {
        assets.remove(handle);
    }
    let mut commands = world.commands();
    let mut node = commands.entity(ctx.entity);
    if mesh {
        node.try_remove::<Mesh2d>();
    }
    if material {
        node.try_remove::<ShaderMaterial2d>();
    }
    node.try_remove::<WaterMesh>();
}

/// Fixed-clock waves advance after physics. Frame clocks and mesh publication run in PostUpdate.
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, SystemSet)]
pub struct Water2dSet;

#[derive(Debug, Default, Clone, Copy)]
pub struct Water2dPlugin;

#[derive(Resource, Default)]
struct Splashes(MessageCursor<WaterSplash2d>);

impl Plugin for Water2dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const PLUGIN: PluginDeclaration =
            PluginDeclaration::new(PluginId::new("nara.water-2d"), PluginCategory::Render)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly);
        &PLUGIN
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<Assets<Mesh2dAsset>>()?
            .init_resource::<Splashes>()?
            .add_message::<WaterSplash2d>()?
            .add_systems(CoreStage::First, latch_clocks)?
            .add_systems(
                CoreStage::FixedUpdate,
                simulate::<true>
                    .in_set(Water2dSet)
                    .in_set(FixedUpdateSet::Simulate)
                    .after(FixedSimSet::PhysicsStep)
                    .before(FixedSimSet::AnimationSample),
            )?
            .add_systems(
                CoreStage::PostUpdate,
                (simulate::<false>, publish)
                    .chain()
                    .in_set(Water2dSet)
                    .after(SpatialConsumerSet::PublishResidency),
            )?;
        #[cfg(feature = "sprite-render")]
        app.add_systems(
            CoreStage::Extract,
            project_first_view
                .after(RenderExtractSet::Views)
                .before(crate::sprite_render::request_textures),
        )?;
        Ok(())
    }
}

fn latch_clocks(
    real: Res<RealTime>,
    mut pools: Query<(&WaterSurface2d, &mut WaterSurface2dState)>,
) {
    for (surface, mut state) in &mut pools {
        state.frame = Some((real.frame, surface.clock, 0));
    }
}

fn simulate<const FIXED: bool>(
    real: Res<RealTime>,
    scaled: Res<VirtualTime>,
    fixed: Res<FixedTime>,
    messages: Res<Messages<WaterSplash2d>>,
    mut cursor: ResMut<Splashes>,
    mut pools: Query<(&WaterSurface2d, &mut WaterSurface2dState)>,
) {
    // Both schedules share one cursor so a physics message is applied exactly once.
    for event in cursor.0.read(&messages) {
        if let Ok((surface, mut state)) = pools.get_mut(event.entity)
            && surface.enabled
        {
            state.configure(surface);
            state.splash(event.local_x, event.velocity, event.radius);
        }
    }
    for (surface, mut state) in &mut pools {
        let (_, clock, used) =
            state
                .frame
                .filter(|f| f.0 == real.frame)
                .unwrap_or((real.frame, surface.clock, 0));
        if (clock == SimClock::Fixed) != FIXED {
            continue;
        }
        let delta = match clock {
            SimClock::Fixed => fixed.delta(),
            SimClock::Real => real.delta,
            SimClock::Virtual => scaled.delta,
        };
        state.configure(surface);
        let steps = state.integrate(surface, delta, simulation::MAX_STEPS - used);
        state.frame = Some((real.frame, clock, used + steps));
    }
}

fn geometry(
    state: &WaterSurface2dState,
    depth: f32,
) -> Result<Mesh2dAsset, crate::mesh2d::Mesh2dError> {
    let n = state.heights().len();
    let mut vertices = Vec::with_capacity(n * 2);
    let mut indices = Vec::with_capacity((n - 1) * 6);
    for (i, &height) in state.heights().iter().enumerate() {
        let u = i as f32 / (n - 1) as f32;
        for (y, v) in [(height, 0.), (-depth, 1.)] {
            vertices.push(Mesh2dVertex {
                position: Vec2::new(state.x(i), y),
                uv: Vec2::new(u, v),
                color: [1.; 4],
            });
        }
        if i > 0 {
            let j = (2 * i) as u32;
            indices.extend([j - 2, j - 1, j, j, j - 1, j + 1]);
        }
    }
    Mesh2dAsset::new(vertices, indices)
}

type Pools<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Ref<'static, WaterSurface2d>,
        &'static mut WaterSurface2dState,
        Option<&'static Mesh2d>,
        Option<&'static WaterMesh>,
        Option<&'static mut ShaderMaterial2d>,
    ),
>;

fn publish(
    mut commands: Commands,
    mut assets: ResMut<Assets<Mesh2dAsset>>,
    mut pools: Pools,
) -> Result<(), BevyError> {
    for (entity, surface, mut state, mesh, slot, material) in &mut pools {
        let mut node = commands.entity(entity);
        let handle = if let Some(slot) = slot {
            slot.handle
        } else {
            let handle = allocate_anonymous_handle().map_err(BevyError::error)?;
            node.try_insert(WaterMesh {
                handle,
                generated_material: material.is_none(),
            });
            handle
        };
        // Fixed clocks can have zero ticks between an edit and presentation.
        if surface.is_changed() {
            state.configure(&surface);
        }
        if state.dirty || surface.is_changed() || assets.get(handle).is_none() {
            assets.insert(
                handle,
                geometry(&state, surface.depth()).map_err(BevyError::error)?,
            );
            state.dirty = false;
        }
        if mesh.is_none_or(|m| m.mesh != handle) {
            let mut instance = mesh
                .cloned()
                .unwrap_or_else(|| Mesh2d::new(handle).with_z_order(1.));
            instance.mesh = handle;
            node.try_insert(instance);
        }
        match material {
            None => {
                node.try_insert(water_2d(surface.params(state.time())).map_err(BevyError::error)?);
            }
            Some(mut binding) if binding.is_water() => {
                if surface.is_changed() || binding.is_added() {
                    *binding = water_2d(surface.params(state.time()))
                        .map_err(BevyError::error)?
                        .with_webgpu_fallback(binding.fallback());
                } else {
                    binding
                        .set_f32("phase", state.time())
                        .map_err(BevyError::error)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

// The entity exposes the first matching view. Each queued draw independently
// projects its presented transform, including parallax and split-screen cameras.
#[cfg(feature = "sprite-render")]
type ProjectedPools<'w, 's> = Query<
    'w,
    's,
    (
        &'static WaterSurface2d,
        &'static GlobalTransform,
        Option<&'static RenderLayers>,
        &'static mut ShaderMaterial2d,
    ),
>;

#[cfg(feature = "sprite-render")]
fn project_first_view(
    views: Option<Res<ExtractedViews>>,
    mut pools: ProjectedPools,
) -> Result<(), BevyError> {
    let Some(views) = views else { return Ok(()) };
    for (surface, global, layers, mut material) in &mut pools {
        if !material.is_water() {
            continue;
        }
        let layers = layers.copied().unwrap_or_default();
        if let Some(mapping) = views
            .as_slice()
            .iter()
            .filter(|v| layers.intersects(RenderLayers::from(v.view_layers)))
            .find_map(|v| v.mapping_2d())
            && let Some(affine) = crate::projected_affine(global)
        {
            surface
                .project(&mut material, mapping, affine)
                .map_err(BevyError::error)?;
        }
    }
    Ok(())
}

#[cfg(feature = "sprite-render")]
impl WaterSurface2d {
    pub(crate) fn project(
        &self,
        material: &mut ShaderMaterial2d,
        mapping: ViewMapping2d,
        affine: Affine2,
    ) -> Result<(), crate::material::MaterialBindingError> {
        let y = mapping.world_to_clip(affine.translation).y;
        let height = mapping.world_vector_to_clip(affine.matrix2.y_axis).y.abs() * self.depth();
        if y.is_finite() && height.is_finite() {
            material.set_f32("surface_screen_y", ((1. - y) * 0.5).clamp(0., 1.))?;
            material.set_f32("screen_height_uv", (height * 0.5).clamp(0., 1.))?;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests;
