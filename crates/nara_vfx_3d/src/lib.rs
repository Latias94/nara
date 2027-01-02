//! Particles, billboards, ribbons, and projected decals for 3D scenes.
//!
//! `runtime` enables effect components, simulation, and cooked scene hydration.
//! `wgpu` adds the render plugin and supports direct installation on a custom 3D pass.

#[cfg(all(test, feature = "wgpu"))]
extern crate self as nara_vfx_3d;

#[cfg(any(feature = "runtime", test))]
mod atlas;
#[cfg(feature = "runtime")]
mod authored;
#[cfg(feature = "runtime")]
mod effect;
#[cfg(feature = "runtime")]
pub use effect::{LoadError as VfxEffect3dLoadError, VfxEffect3dInstance, VfxEffect3dLoader};
#[cfg(feature = "runtime")]
pub use nara_render_data_3d::{
    DecalAffectMask3d, DecalAngleFade3d, DecalDistanceFade3d, DecalFlipbook3d, DecalMode3d,
    GpuParticleTrail3d, LitDecalSnapshot3d, ParticleAttractor3d, ParticleClockPolicy3d,
    ParticleCollider3d, ParticleInteractions3d, SubEmitterRule3d, SubEmitterTrigger3d,
};
#[cfg(feature = "wgpu")]
mod gpu;
#[cfg(feature = "runtime")]
mod vfx;

#[cfg(feature = "wgpu")]
pub use gpu::{
    DecalDiagnostics, DecalStats, MAX_PARTICLE_INTERACTORS, ParticleInteractionStats,
    StaticSdfVolume3d, Vfx3dRenderPlugin, VfxBudgetDiagnostics, install_vfx_3d,
};
#[cfg(feature = "runtime")]
pub use nara_render_data_3d::{
    GpuParticleAtlas3d, GpuParticleMesh3d, GpuParticleRenderer3d, GpuParticleWorldInteraction3d,
};
#[cfg(feature = "runtime")]
pub use vfx::{
    Billboard3d, BillboardAlignment3d, BladeTrail3d, Decal3d, DecalCoverage3d, DecalMaterial3d,
    DecalPbrMaterial3d, EmissionShape3d, GpuParticleEmitter3d, GpuParticlePlayback,
    GpuParticlePlaybackMode, GpuParticleSpawnShape3d, LifetimeCurve, LifetimeCurveError,
    MAX_GPU_PARTICLES_PER_EMITTER, MAX_PARTICLES_PER_EMITTER, MAX_POINTS_PER_TRAIL,
    MAX_VFX_INSTANCES_PER_FRAME, NotDecalReceiver, ParticleEmitter3d, ParticleFixedState3d,
    ParticleSettings3d, ParticleShape3d, Trail3d, TrailSettings3d, VfxBlend3d, VfxBlendMode,
    VfxBudgetStats, VfxLighting3d, VfxPriority, VfxSimulationSet,
};
#[cfg(feature = "wgpu")]
mod shader {
    pub(crate) mod builtin {
        include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
    }

    #[test]
    fn builtins_validate() {
        for (name, source) in builtin::all_builtins() {
            let module = naga::front::wgsl::parse_str(source)
                .unwrap_or_else(|error| panic!("{name}: {}", error.emit_to_string(source)));
            naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::default()
                    | naga::valid::Capabilities::LINEAR_INTERPOLATION,
            )
            .validate(&module)
            .unwrap_or_else(|error| panic!("{name}: {}", error.emit_to_string(source)));
        }
    }
}

#[cfg(feature = "runtime")]
pub use simulation::Vfx3dSimulationPlugin;

#[cfg(feature = "runtime")]
mod simulation {
    use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};

    pub(super) const ID: PluginId = PluginId::new("nara.vfx.3d.simulation");

    /// Advances 3D effects after spatial propagation and socket synchronization.
    #[derive(Debug, Default)]
    pub struct Vfx3dSimulationPlugin;

    impl Plugin for Vfx3dSimulationPlugin {
        fn declaration() -> &'static PluginDeclaration {
            const DECLARATION: PluginDeclaration =
                PluginDeclaration::new(ID, PluginCategory::Runtime)
                    .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable)
                    .requires_plugins(&[
                        nara_asset::ASSET_PLUGIN_ID,
                        nara_scene::spatial::SPATIAL_PLUGIN_ID,
                    ]);
            &DECLARATION
        }

        fn build(&self, app: &mut App) -> Result<(), PluginError> {
            crate::authored::install(app)?;
            crate::vfx::install(app)
        }
    }
}

/// Common components and plugins for 3D effects.
#[cfg(feature = "runtime")]
pub mod prelude {
    #[cfg(feature = "wgpu")]
    pub use crate::Vfx3dRenderPlugin;
    pub use crate::{
        Billboard3d, BillboardAlignment3d, BladeTrail3d, Decal3d, DecalCoverage3d, DecalMaterial3d,
        DecalMode3d, DecalPbrMaterial3d, EmissionShape3d, GpuParticleAtlas3d, GpuParticleEmitter3d,
        GpuParticleMesh3d, GpuParticlePlayback, GpuParticlePlaybackMode, GpuParticleRenderer3d,
        GpuParticleSpawnShape3d, GpuParticleTrail3d, GpuParticleWorldInteraction3d, LifetimeCurve,
        NotDecalReceiver, ParticleClockPolicy3d, ParticleEmitter3d, ParticleFixedState3d,
        ParticleInteractions3d, ParticleSettings3d, ParticleShape3d, Trail3d, TrailSettings3d,
        Vfx3dSimulationPlugin, VfxBlend3d, VfxBlendMode, VfxEffect3dInstance, VfxLighting3d,
        VfxSimulationSet,
    };
}
