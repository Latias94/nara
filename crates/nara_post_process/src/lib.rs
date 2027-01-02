//! Shared 2D and 3D stock post-process passes and custom fullscreen materials.

use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_render_core::{
    gpu::{PostProcessPass, PostProcessStage, RenderPassRegistry},
    graph::{GraphError, PassId},
};

mod custom;
mod effects;
pub mod fusion;

/// Build-time compiled WGSL for stock post-process passes.
pub mod shader {
    #[doc(hidden)]
    pub mod builtin {
        include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
    }
}

pub use custom::{
    CustomPostProcess, CustomPostProcessStack, FullscreenMaterial, FullscreenMaterialAppExt,
    FullscreenShader, MaterialPass, PostBlendMode, PostProcessRegistryExt,
};
pub use effects::{ColorGrading, Fxaa, SelectionOutline};
pub use nara_render_core::gpu::post_process::{
    COLOR_GRADING_PASS, FXAA_PASS, PostProcessShaderDiagnostic,
};

/// Plugin identifier for [`PostProcessPlugin`].
pub const POST_PROCESS_PLUGIN_ID: PluginId = PluginId::new("nara.post_process");

const POST_PROCESS_PLUGIN_DECLARATION: PluginDeclaration =
    PluginDeclaration::new(POST_PROCESS_PLUGIN_ID, PluginCategory::Render)
        .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly);

const CUSTOM_STAGES: [PostProcessStage; 5] = [
    PostProcessStage::BeforeTransparent,
    PostProcessStage::AfterView,
    PostProcessStage::BeforeToneMapping,
    PostProcessStage::AfterBloom,
    PostProcessStage::AfterToneMapping,
];

/// Registers the stock color grading, FXAA, and per-stage custom fullscreen material passes
/// into the world's pending [`RenderPassRegistry`].
#[derive(Debug, Default, Clone, Copy)]
pub struct PostProcessPlugin;

impl Plugin for PostProcessPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &POST_PROCESS_PLUGIN_DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        let world = app.world_mut()?;
        world.init_non_send::<RenderPassRegistry>();
        register_stock_post_process(&mut world.non_send_mut::<RenderPassRegistry>());
        Ok(())
    }
}

/// Registers the stock color grading, FXAA, and per-stage custom fullscreen material passes
/// in canonical order. Passes whose ID is already registered are left untouched.
pub fn register_stock_post_process(registry: &mut RenderPassRegistry) {
    register_if_absent(
        registry,
        COLOR_GRADING_PASS,
        PostProcessStage::AfterToneMapping,
        ColorGrading::default(),
    );
    register_if_absent(
        registry,
        FXAA_PASS,
        PostProcessStage::AfterToneMapping,
        Fxaa::default(),
    );
    for stage in CUSTOM_STAGES {
        register_if_absent(
            registry,
            CustomPostProcess::pass_id(stage),
            stage,
            MaterialPass::custom(stage),
        );
    }
}

fn register_if_absent(
    registry: &mut RenderPassRegistry,
    id: PassId,
    stage: PostProcessStage,
    pass: impl PostProcessPass + 'static,
) {
    if let Err(error) = registry.register_post_process(id, stage, pass) {
        debug_assert!(matches!(error, GraphError::DuplicatePass(existing) if existing == id));
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../tests/support"]
mod test_support {
    pub(crate) use nara_render_core as render_core;

    #[allow(dead_code)]
    pub(crate) mod gpu;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expected_stock_passes() -> Vec<(PassId, PostProcessStage)> {
        vec![
            (COLOR_GRADING_PASS, PostProcessStage::AfterToneMapping),
            (FXAA_PASS, PostProcessStage::AfterToneMapping),
            (
                CustomPostProcess::pass_id(PostProcessStage::BeforeTransparent),
                PostProcessStage::BeforeTransparent,
            ),
            (
                CustomPostProcess::pass_id(PostProcessStage::AfterView),
                PostProcessStage::AfterView,
            ),
            (
                CustomPostProcess::pass_id(PostProcessStage::BeforeToneMapping),
                PostProcessStage::BeforeToneMapping,
            ),
            (
                CustomPostProcess::pass_id(PostProcessStage::AfterBloom),
                PostProcessStage::AfterBloom,
            ),
            (
                CustomPostProcess::pass_id(PostProcessStage::AfterToneMapping),
                PostProcessStage::AfterToneMapping,
            ),
        ]
    }

    #[test]
    fn register_stock_post_process_is_ordered_and_idempotent() {
        let mut registry = RenderPassRegistry::default();
        register_stock_post_process(&mut registry);
        register_stock_post_process(&mut registry);
        let registered: Vec<_> = registry
            .post_processes()
            .map(|(_, id, stage, _, _)| (id, stage))
            .collect();
        assert_eq!(registered, expected_stock_passes());
    }

    #[test]
    fn post_process_plugin_installs_stock_passes_into_pending_registry() {
        let mut app = App::new();
        app.add_plugin(PostProcessPlugin).unwrap();
        let registered: Vec<_> = app
            .world()
            .non_send::<RenderPassRegistry>()
            .post_processes()
            .map(|(_, id, stage, _, _)| (id, stage))
            .collect();
        assert_eq!(registered, expected_stock_passes());
    }
}
