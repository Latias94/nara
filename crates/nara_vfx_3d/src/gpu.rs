use std::collections::HashMap;

use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_ecs::World;
use nara_render_3d::DecalFrustum3d;
use nara_render_3d::{
    DecalTargets3d, EffectView3d, Gpu3dPass, RenderEffects3d, SortedTransparency3d,
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderTarget, RenderViewId, ViewPipelineId,
    gpu::{
        GpuAllocationId, RenderPassContext, RenderPassRegistry, RenderTargetView, WgpuRenderError,
    },
};
use nara_render_data::RenderLayers;

use crate::vfx::{VfxQueries, VfxScene};

mod common;
mod decals;
pub use decals::{DecalDiagnostics, DecalStats};
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../tests/common/mod.rs"]
mod readback;
mod vfx;
pub use vfx::gpu_particles::{
    MAX_PARTICLE_INTERACTORS, ParticleInteractionStats, StaticSdfVolume3d,
};

const ID: PluginId = PluginId::new("nara.vfx.3d.render");

/// Latest capture and view budgets. Custom hosts can install this resource before extraction.
#[derive(Default, Clone, nara_ecs::Resource)]
pub struct VfxBudgetDiagnostics(std::sync::Arc<common::SyncCell<BudgetRecords>>);

#[derive(Default)]
struct BudgetRecords {
    particle_interactions: ParticleInteractionStats,
    degraded_particle_pools: usize,
    targets: HashMap<RenderTarget, crate::VfxBudgetStats>,
    views: HashMap<(RenderTarget, nara_render_core::RenderViewId), crate::VfxBudgetStats>,
}
impl VfxBudgetDiagnostics {
    fn records(&self) -> std::sync::MutexGuard<'_, BudgetRecords> {
        self.0.lock()
    }
    /// Interactors admitted for the most recent shared simulation capture, counted once across views.
    #[must_use]
    pub fn particle_interactions(&self) -> ParticleInteractionStats {
        self.records().particle_interactions
    }
    /// Number of particle pools reduced or skipped by residency admission this extraction.
    pub fn degraded_particle_pools(&self) -> usize {
        self.records().degraded_particle_pools
    }
    pub fn target(&self, target: RenderTarget) -> Option<crate::VfxBudgetStats> {
        self.records().targets.get(&target).copied()
    }
    pub fn view(
        &self,
        target: RenderTarget,
        id: nara_render_core::RenderViewId,
    ) -> Option<crate::VfxBudgetStats> {
        self.records().views.get(&(target, id)).copied()
    }
}

/// Installs the 3D effects on the stock render pipeline.
#[derive(Debug, Default)]
pub struct Vfx3dRenderPlugin;

impl Plugin for Vfx3dRenderPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration = PluginDeclaration::new(ID, PluginCategory::Render)
            .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
            .requires_plugins(&[
                crate::simulation::ID,
                nara_render_3d::RENDER_3D_CORE_PLUGIN_ID,
            ]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<VfxBudgetDiagnostics>()?;
        app.init_resource::<DecalDiagnostics>()?;
        let world = app.world_mut()?;
        let mut passes = world.non_send_mut::<RenderPassRegistry>();
        let pass = passes
            .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
            .ok_or_else(|| PluginError::SetupFailed {
                plugin: ID,
                message: "3D effects require a registered Gpu3dPass".into(),
            })?;
        install_vfx_3d(pass);
        Ok(())
    }
}

/// Installs the 3D effects once on a custom or offscreen renderer's stock pass.
pub fn install_vfx_3d(pass: &mut Gpu3dPass) {
    let effects = Effects::default();
    let replay = effects.transparency.reactive.clone();
    let particles = vfx::gpu_particles::GpuParticles::with_replay(&replay);
    pass.register_feature(effects.transparency.atmosphere.clone());
    pass.register_feature(replay);
    pass.set_effects(effects);
    pass.register_feature(particles);
}

#[derive(Default)]
struct CapturedEffects {
    transparency: VfxScene,
    visibility: HashMap<RenderViewId, nara_render_3d::ViewVisibility>,
    decals: decals::DecalScene,
}

#[derive(Default)]
struct Effects {
    queries: VfxQueries,
    pending_targets: HashMap<RenderTarget, std::sync::Arc<[ExtractedView]>>,
    captures: HashMap<RenderTarget, CapturedEffects>,
    active: Option<RenderTarget>,
    transparency: vfx::GpuVfx,
    decals: decals::GpuDecals,
}

const OWNER: nara_render_3d::EffectPsoOwnerId =
    nara_render_3d::EffectPsoOwnerId("nara.vfx.3d.sorted");
impl RenderEffects3d for Effects {
    fn pso_shader_fingerprint(&self) -> [u8; 32] {
        use crate::shader::builtin::*;
        OWNER.shader_fingerprint(&[VFX(), VFX_1X(), DECALS(), DECALS_1X()])
    }
    fn collect_pso_recipes(
        &self,
        view: &nara_render_3d::EffectPsoView3d,
        out: &mut Vec<nara_render_3d::EffectPsoRecipeKey3d>,
    ) {
        use nara_render_3d::{EffectPsoPassKind as Pass, EffectPsoRecipeKey3d as Key};
        let mut add = |pass, variant| {
            let key = Key {
                owner: OWNER,
                view: *view,
                pass,
                variant,
            };
            if !out.contains(&key) {
                out.push(key);
            }
        };
        for c in self.captures.values() {
            if c.decals.projected() {
                add(Pass::ProjectedDecal, 0);
            }
            for style in &c.transparency.styles {
                let topology = style.mesh.as_ref().map_or(0, |m| {
                    1 + nara_render_core::gpu::mesh_asset::primitive_topology(m.topology()) as u64
                });
                if style.reactive {
                    add(Pass::ReactiveMask, topology);
                }
                add(
                    Pass::SortedTransparency,
                    topology
                        | (u64::from(style.lit) << 3)
                        | (u64::from(style.blend == crate::VfxBlendMode::Additive) << 4),
                );
            }
        }
    }
    fn prewarm_pso(
        &mut self,
        ctx: &nara_render_3d::EffectPsoContext3d<'_>,
        recipe: &nara_render_3d::EffectPsoRecipeKey3d,
    ) -> nara_render_3d::PsoPrewarmOutcome {
        use nara_render_3d::{EffectPsoPassKind as Pass, PsoPrewarmOutcome as Result};
        if recipe.owner != OWNER {
            return Result::Unsupported;
        }
        match recipe.pass {
            Pass::ProjectedDecal => self.decals.prewarm(ctx, recipe.view),
            Pass::SortedTransparency | Pass::ReactiveMask => self.transparency.prewarm(ctx, recipe),
            _ => Result::Unsupported,
        }
    }

    fn begin_frame(&mut self, frame: u64, targets: &[&RenderFramePacket]) {
        self.active = None;
        let active = &mut self.pending_targets;
        active.clear();
        active.extend(
            targets
                .iter()
                .filter(|packet| !packet.views().is_empty())
                .map(|packet| (packet.target().logical_id(), packet.shared_views())),
        );
        self.captures
            .retain(|target, _| active.contains_key(target));
        if let Some(diagnostics) = &self.transparency.diagnostics {
            let mut records = diagnostics.records();
            records
                .targets
                .retain(|target, _| active.contains_key(target));
            records.views.clear();
        }
        self.transparency.begin_frame();
        self.decals.begin_frame(frame);
    }

    fn abort_frame(&mut self) {
        self.active = None;
        self.transparency.abort_frame();
        self.decals.abort_frame();
    }

    fn clear_caches(&mut self) {
        self.transparency.clear_caches();
        self.decals.clear_caches();
    }

    fn extract(
        &mut self,
        world: &World,
        target: RenderTarget,
        layers: RenderLayers,
        eligible: &dyn Fn(
            nara_ecs::Entity,
            RenderLayers,
            Option<nara_core::BoundingSphere>,
        ) -> bool,
        receivers: &mut dyn Iterator<Item = (RenderLayers, DecalFrustum3d)>,
    ) {
        let views = self.pending_targets.remove(&target);
        let capture = self.captures.entry(target).or_default();
        capture.transparency.capture_eligible(
            world,
            layers,
            &mut self.queries,
            crate::MAX_VFX_INSTANCES_PER_FRAME,
            eligible,
        );
        if capture.transparency.styles.iter().any(|s| !s.lit) {
            self.transparency
                .atmosphere
                .register(views.as_deref().unwrap_or_default());
        }
        capture.visibility.clear();
        if capture.transparency.styles.iter().any(|s| s.lit) {
            for view in views.as_deref().unwrap_or_default() {
                capture.visibility.insert(
                    view.id,
                    nara_render_3d::ViewVisibility::capture(world, view),
                );
            }
        }
        self.transparency.diagnostics = world.get_resource::<VfxBudgetDiagnostics>().cloned();
        if let Some(diagnostics) = &self.transparency.diagnostics {
            diagnostics
                .records()
                .targets
                .insert(target, capture.transparency.stats);
        }
        capture.decals.capture(world, receivers);
        self.decals.set_budget(
            nara_render_core::gpu::RenderMemoryPressure::budget(world)
                .resolved_vfx_gpu_budget_bytes(),
        );
        self.decals.diagnostics = world.get_resource::<DecalDiagnostics>().cloned();
        if let Some(d) = &self.decals.diagnostics {
            for view in views.as_deref().unwrap_or_default() {
                d.publish(
                    target,
                    view.id,
                    DecalStats {
                        lit_decal_count: capture.decals.lit.items.len(),
                        ..Default::default()
                    },
                );
            }
        }
        self.active = Some(target);
    }

    fn select_target(&mut self, target: RenderTarget) {
        self.active = Some(target);
    }

    fn lit_decals_snapshot(&self) -> &[nara_render_data_3d::LitDecalItem3d] {
        self.active
            .and_then(|t| self.captures.get(&t))
            .map_or(&[], |c| c.decals.lit.items.as_slice())
    }
    fn needs_scene_lighting(&self) -> bool {
        self.active
            .is_some_and(|target| self.needs_scene_lighting_for_target(target))
    }
    fn needs_scene_lighting_for_target(&self, target: RenderTarget) -> bool {
        !self.pending_targets.contains_key(&target)
            && self
                .captures
                .get(&target)
                .is_some_and(|c| c.transparency.styles.iter().any(|s| s.lit))
    }
    fn inspect_lighting_demand_for_view(&self, world: &World, view: &ExtractedView) -> bool {
        has_lit_cpu_sources(world)
            && inspect_cpu_view(
                world,
                view,
                &mut VfxScene::default(),
                &mut VfxQueries::default(),
                |style| style.lit,
            )
    }

    fn needs_scene_lighting_for_view(&self, view: &ExtractedView) -> bool {
        let Some(mapping) = view.mapping_3d() else {
            return false;
        };
        let Some(capture) = self
            .captures
            .get(&view.target)
            .filter(|_| !self.pending_targets.contains_key(&view.target))
        else {
            return false;
        };
        let scene = &capture.transparency;
        if !scene.styles.iter().any(|style| style.lit) {
            return false;
        }
        let fallback =
            nara_render_3d::ViewVisibility::from(RenderLayers::from_mask(view.view_layers));
        let visibility = capture.visibility.get(&view.id).unwrap_or(&fallback);
        let frustum = DecalFrustum3d::from_mapping(mapping, None);
        scene.items.iter().any(|item| {
            let style = &scene.styles[item.style];
            style.lit
                && visibility.sees(style.entity, style.layers)
                && frustum
                    .zip(item.bounds)
                    .is_none_or(|(frustum, bounds)| frustum.intersects_sphere(bounds))
        })
    }

    fn inspect_lighting_demand(&self, world: &World, target: RenderTarget) -> bool {
        if !has_lit_cpu_sources(world) {
            return false;
        }
        let mut scene = VfxScene::default();
        let mut queries = VfxQueries::default();
        if let Some(views) = world.get_resource::<nara_render_core::ExtractedViews>()
            && !views.as_slice().is_empty()
        {
            return views.as_slice().iter().any(|view| {
                nara_render_core::frame::targets_match(view.target, target, None)
                    && inspect_cpu_view(world, view, &mut scene, &mut queries, |style| style.lit)
            });
        }
        // Headless callers can inspect before a render host publishes its views.
        let Some(mut cameras) = world.try_query::<(nara_ecs::Entity, &nara_render_data::Camera)>()
        else {
            return false;
        };
        cameras.iter(world).any(|(e, c)| {
            if !c.enabled
                || !nara_render_core::frame::targets_match(c.target, target, None)
                || c.pbr().is_none()
            {
                return false;
            }
            let visibility = nara_render_3d::ViewVisibility::with_layers(world, e, c.render_layers);
            scene.capture_eligible(
                world,
                c.render_layers,
                &mut queries,
                crate::MAX_VFX_INSTANCES_PER_FRAME,
                &|e, layers, _| visibility.sees(e, layers),
            );
            scene.styles.iter().any(|s| s.lit)
        })
    }
    fn has_decals(
        &self,
        visibility: &nara_render_3d::ViewVisibility,
        frustum: &DecalFrustum3d,
    ) -> bool {
        self.active
            .and_then(|target| self.captures.get(&target))
            .is_some_and(|capture| capture.decals.has_for_view(visibility, frustum))
    }

    fn has_transparency(&self, visibility: &nara_render_3d::ViewVisibility) -> bool {
        self.active
            .and_then(|target| self.captures.get(&target))
            .is_some_and(|capture| capture.transparency.has_visible(visibility))
    }

    fn record_decals(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: EffectView3d<'_>,
        targets: DecalTargets3d<'_>,
    ) -> Result<(), WgpuRenderError> {
        let capture = self
            .active
            .and_then(|target| self.captures.get(&target))
            .ok_or(WgpuRenderError::InvalidTarget("missing 3D decal capture"))?;
        self.decals.record(context, &capture.decals, view, targets)
    }

    fn prepare_transparency(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: EffectView3d<'_>,
        color: RenderTargetView<'_>,
        depth: RenderTargetView<'_>,
        depth_residency: Option<GpuAllocationId>,
    ) -> Result<Option<&mut dyn SortedTransparency3d>, WgpuRenderError> {
        let capture = self
            .active
            .and_then(|target| self.captures.get(&target))
            .ok_or(WgpuRenderError::InvalidTarget(
                "missing 3D transparency capture",
            ))?;
        self.transparency.prepare(
            context,
            &capture.transparency,
            view,
            color,
            depth,
            depth_residency,
        )
    }
}

fn cpu_source(e: nara_ecs::EntityRef<'_>) -> bool {
    e.contains::<crate::Billboard3d>()
        || e.contains::<crate::ParticleEmitter3d>()
        || e.contains::<crate::Trail3d>()
        || e.contains::<crate::BladeTrail3d>()
}

// Skip per-view geometry capture for unlit scenes and GPU-only particle families.
fn has_lit_cpu_sources(world: &World) -> bool {
    world
        .try_query::<(nara_ecs::EntityRef, &crate::VfxLighting3d)>()
        .is_some_and(|mut q| {
            q.iter(world)
                .any(|(e, lighting)| lighting.lit && cpu_source(e))
        })
        || world
            .try_query::<&crate::BladeTrail3d>()
            .is_some_and(|mut q| q.iter(world).any(|blade| blade.lit))
}

fn inspect_cpu_view(
    world: &World,
    view: &nara_render_core::ExtractedView,
    scene: &mut VfxScene,
    queries: &mut VfxQueries,
    matches: impl Fn(&crate::vfx::VfxStyle) -> bool,
) -> bool {
    let Some(mapping) = view.mapping_3d() else {
        return false;
    };
    let visibility = nara_render_3d::ViewVisibility::capture(world, view);
    let frustum = DecalFrustum3d::from_mapping(mapping, None);
    scene.capture_eligible(
        world,
        visibility.layers(),
        queries,
        crate::MAX_VFX_INSTANCES_PER_FRAME,
        &|e, layers, bounds| {
            visibility.sees(e, layers)
                && frustum
                    .zip(bounds)
                    .is_none_or(|(frustum, bounds)| frustum.intersects_sphere(bounds))
        },
    );
    scene
        .items
        .iter()
        .any(|item| matches(&scene.styles[item.style]))
}
