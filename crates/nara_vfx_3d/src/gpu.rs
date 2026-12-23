use std::collections::HashMap;

use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_ecs::World;
use nara_render_3d::{
    DecalTargets3d, EffectView3d, Gpu3dPass, RenderEffects3d, SortedTransparency3d,
};
use nara_render_core::{
    RenderFramePacket, RenderTarget, ViewPipelineId,
    gpu::{
        GpuAllocationId, RenderPassContext, RenderPassRegistry, RenderTargetView, WgpuRenderError,
    },
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::Frustum;

use crate::vfx::{VfxQueries, VfxScene};

mod active_groups;
mod decals;
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../tests/common/mod.rs"]
mod readback;
mod vfx;

const ID: PluginId = PluginId::new("nara.vfx.3d.render");

/// Latest capture and view budgets. Custom hosts can install this resource before extraction.
#[derive(Default, Clone, nara_ecs::Resource)]
pub struct VfxBudgetDiagnostics(std::sync::Arc<std::sync::Mutex<BudgetRecords>>);

#[derive(Default)]
struct BudgetRecords {
    targets: HashMap<RenderTarget, crate::VfxBudgetStats>,
    views: HashMap<(RenderTarget, nara_render_core::RenderViewId), crate::VfxBudgetStats>,
}
impl VfxBudgetDiagnostics {
    fn records(&self) -> std::sync::MutexGuard<'_, BudgetRecords> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
    pass.set_effects(Effects::default());
    pass.register_feature(vfx::gpu_particles::GpuParticles::default());
}

#[derive(Default)]
struct CapturedEffects {
    transparency: VfxScene,
    decals: decals::DecalScene,
}

#[derive(Default)]
struct Effects {
    queries: VfxQueries,
    captures: HashMap<RenderTarget, CapturedEffects>,
    active: Option<RenderTarget>,
    transparency: vfx::GpuVfx,
    decals: decals::GpuDecals,
}

impl RenderEffects3d for Effects {
    fn begin_frame(&mut self, frame: u64, targets: &[&RenderFramePacket]) {
        self.active = None;
        let active: std::collections::HashSet<_> = targets
            .iter()
            .filter(|packet| !packet.views().is_empty())
            .map(|packet| packet.target().logical_id())
            .collect();
        self.captures.retain(|target, _| active.contains(target));
        if let Some(diagnostics) = &self.transparency.diagnostics {
            let mut records = diagnostics.records();
            records.targets.retain(|target, _| active.contains(target));
            records.views.clear();
        }
        self.transparency.begin_frame(frame);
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
        receivers: &mut dyn Iterator<Item = (RenderLayers, Frustum)>,
    ) {
        let capture = self.captures.entry(target).or_default();
        capture.transparency.capture_eligible(
            world,
            layers,
            &mut self.queries,
            crate::MAX_VFX_INSTANCES_PER_FRAME,
            eligible,
        );
        self.transparency.diagnostics = world.get_resource::<VfxBudgetDiagnostics>().cloned();
        if let Some(diagnostics) = &self.transparency.diagnostics {
            diagnostics
                .records()
                .targets
                .insert(target, capture.transparency.stats);
        }
        capture.decals.capture(world, receivers);
    }

    fn select_target(&mut self, target: RenderTarget) {
        self.active = Some(target);
    }

    fn has_decals(&self, visibility: &nara_render_3d::ViewVisibility, frustum: &Frustum) -> bool {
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
