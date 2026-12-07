//! Headless, GPU- and window-free rendering authoring components and schema registrars.
//!
//! `nara_render_data` sits strictly above `nara_core`, `nara_ecs`, `nara_asset`, `nara_reflect`,
//! and `nara_scene` (one-way `nara_render_data -> nara_scene`) and strictly free of `wgpu`,
//! `winit`, and native audio/input device crates. Both GPU renderers (`nara_render_2d`,
//! `nara_render_3d`, `nara_ui`) and headless tooling (`nara_project`) share exact Rust component
//! identities from this crate.

pub mod animation;
mod components2d;
mod components3d;
mod layers;
mod lighting2d;
mod material;
pub mod mesh2d;
mod particles;
mod sprite;
mod world_ui;

pub use components2d::{
    CameraBounds2d, CameraRig2d, CameraShake2d, ParallaxLayer2d, Pickable2d, Trail2d,
};
pub use components3d::{
    EnvironmentSettings3d, GtaoSettings, LodGroup3d, LodLevel3d, LodSettings3d, NotShadowCaster,
    NotShadowReceiver, OrbitCamera3d, Outline3d, ProceduralSky, ShadowLodPolicy, SpringArm3d,
    SpringArmSweep3d,
};
pub use layers::RenderLayers;
pub use lighting2d::{LightOccluder2d, Lighting2d, PointLight2d, SpotLight2d, Unlit2d};
pub use material::{SpriteMaterialCodecError, SpriteMaterialData};
pub use mesh2d::Mesh2dSource;
pub use nara_core::RenderLayerMask;
pub use particles::{
    EmissionShape2d, MAX_PARTICLES_PER_EMITTER_2D, ParticleClock2d, ParticleColorRamp2d,
    ParticleColorStop2d, ParticleEmitter2d, ParticleEmitterConfig, ParticleEmitterError,
    ParticleRange2d, ParticleSizeRamp2d, ParticleSizeStop2d,
};
pub use sprite::{AlphaMode2d, SpriteAnchor, TextureRegion};
pub use world_ui::{WorldUi3d, WorldUiBillboard, WorldUiResolution, WorldUiSource};

macro_rules! render_components {
    ($visit:ident) => {
        $visit!(
            RenderLayers,
            NotShadowCaster,
            NotShadowReceiver,
            Unlit2d,
            Pickable2d,
            PointLight2d,
            SpotLight2d,
            Lighting2d,
            LightOccluder2d,
            ParallaxLayer2d,
            Trail2d,
            CameraBounds2d,
            CameraRig2d,
            CameraShake2d,
            ParticleEmitter2d,
            Mesh2dSource,
            LodGroup3d,
            LodSettings3d,
            Outline3d,
            ProceduralSky,
            GtaoSettings,
            EnvironmentSettings3d,
            OrbitCamera3d,
            SpringArm3d,
            WorldUi3d,
        )
    };
}

/// Returns the complete built-in rendering authoring catalog.
pub fn builtin_render_data_schemas()
-> Result<Vec<nara_reflect::ComponentSchema>, nara_reflect::ComponentCodecError> {
    use nara_reflect::Schema as _;

    macro_rules! schemas {
        ($($component:ty,)*) => { Ok(vec![$(<$component>::type_schema()?),*]) };
    }
    render_components!(schemas)
}

/// Registers the built-in schemas with reflection and native scene loading when installed.
#[cfg(feature = "runtime")]
pub fn register_render_data_schemas(
    app: &mut nara_app::App,
) -> Result<(), Box<nara_scene::SceneError>> {
    use nara_scene::register_builtin_scene_component;

    macro_rules! register {
        ($($component:ty,)*) => {{ $(register_builtin_scene_component::<$component>(app)?;)* }};
    }
    render_components!(register);
    Ok(())
}

#[cfg(feature = "runtime")]
pub const RENDER_DATA_PLUGIN_ID: nara_app::PluginId = nara_app::PluginId::new("nara.render.data");

/// Registers built-in rendering authoring schemas with any installed reflection or scene registry.
#[cfg(feature = "runtime")]
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderDataPlugin;

#[cfg(feature = "runtime")]
impl nara_app::Plugin for RenderDataPlugin {
    fn declaration() -> &'static nara_app::PluginDeclaration {
        const DECLARATION: nara_app::PluginDeclaration =
            nara_app::PluginDeclaration::new(RENDER_DATA_PLUGIN_ID, nara_app::PluginCategory::Core);
        &DECLARATION
    }

    fn build(&self, app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        register_render_data_schemas(app).map_err(|error| nara_app::PluginError::SetupFailed {
            plugin: RENDER_DATA_PLUGIN_ID,
            message: error.to_string(),
        })
    }

    fn finish(&self, app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        register_render_data_schemas(app).map_err(|error| nara_app::PluginError::SetupFailed {
            plugin: RENDER_DATA_PLUGIN_ID,
            message: error.to_string(),
        })
    }
}

#[cfg(all(test, feature = "runtime"))]
mod tests {
    use nara_app::App;
    use nara_ecs::Component;
    use nara_reflect::{ComponentRegistryPlugin, RegisterSchema, Schema, SchemaRegistrationError};
    use nara_scene::SceneError;

    use super::{RenderLayers, register_render_data_schemas};

    #[derive(Component, Schema)]
    #[schema(id = "nara.RenderLayers", version = 1)]
    struct ConflictingLayers {
        mask: String,
    }

    #[test]
    fn reflection_only_registration_reuses_equal_schemas_and_rejects_conflicts() {
        let mut app = App::new();
        app.add_plugin(ComponentRegistryPlugin).unwrap();
        app.register_schema::<RenderLayers>().unwrap();
        register_render_data_schemas(&mut app).unwrap();

        let mut conflicting = App::new();
        conflicting.add_plugin(ComponentRegistryPlugin).unwrap();
        conflicting.register_schema::<ConflictingLayers>().unwrap();
        assert!(matches!(
            *register_render_data_schemas(&mut conflicting).unwrap_err(),
            SceneError::Registration(SchemaRegistrationError::Catalog(_))
        ));
    }
}
