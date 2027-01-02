#![forbid(unsafe_code)]

//! Headless, GPU- and window-free shared and 2D rendering and gameplay authoring components.
//!
//! It stays free of `wgpu`, `winit`, `nara_window`, `nara_render_core`, `nara_render_data_3d`,
//! and native audio/input device crates. GPU renderers and headless tooling (`nara_project`,
//! `nara_editor_core`) share exact Rust component identities from this crate.

macro_rules! render_setters {
    ($($method:ident($field:ident: $ty:ty)),+ $(,)?) => {$(
        #[doc = concat!("Sets [`Self::", stringify!($field), "`].")]
        #[must_use]
        pub const fn $method(mut self, $field: $ty) -> Self {
            self.$field = $field;
            self
        }
    )+};
}

mod asset_links;
mod gi2d;
mod sdf_shape_2d;
mod spline_terrain_2d;
pub use gi2d::*;
pub use sdf_shape_2d::*;
pub use spline_terrain_2d::*;
mod volumes;
pub use volumes::*;
mod camera;
pub use camera::*;
mod camera_presentation;
mod canvas_group_2d;
mod components2d;
#[doc(hidden)]
pub mod dirty_revision;
pub mod gpu_particle_playback;
mod gpu_particles2d;

mod bitmap_ascii;
mod layers;
mod lighting2d;
mod material;
pub mod material_animation;
pub use material_animation::{
    MaterialAnimationTarget, MaterialParameterOverrides, MaterialParameterValue,
};
pub mod dynamic_mesh2d;
pub use dynamic_mesh2d::*;
mod glyph_residency;
pub mod mesh2d;
mod multi_mesh_2d;
#[doc(hidden)]
pub mod multi_mesh_batch;
pub mod particles;
mod projection3d;
mod skeleton2d;
mod sprite;
mod text2d;
pub use glyph_residency::*;
mod tile_animation;
pub use text2d::*;
pub use tile_animation::*;
mod global_shader_params;

pub use camera_presentation::{CameraPresentationPoses, InternalViewProducer};
pub use canvas_group_2d::{
    BackBufferCopy2d, BackBufferSprite2d, CanvasBlendMode2d, CanvasGroup2d, ClipMask2d,
    SpriteMask2d, SpriteMaskMode, SpriteMaskReceiver2d,
};
pub use components2d::{ParallaxLayer2d, Pickable2d, Trail2d};
pub use dirty_revision::{DirtyRevisionStats, FullFallbackReason};
pub use global_shader_params::GlobalShaderParams;
pub use gpu_particle_playback::{
    GpuParticleDimension, GpuParticlePlayback, GpuParticlePlaybackMode,
};
pub use gpu_particles2d::{
    GpuParticleEmitter2d, GpuParticleSpawnShape2d, MAX_GPU_PARTICLES_PER_EMITTER_2D,
};
pub use layers::RenderLayers;
pub use lighting2d::{
    DirectionalLight2d, Emissive2d, InvalidOccluderPolygon, LightBlendMode2d, LightInfluence2d,
    LightMaskChannel2d, LightOccluder2d, LightOccluderOptions2d, LightOccluderShape2d,
    LightReceiver2d, LightShadow2d, LightSurface2d, LightTransmittance2d, LightZRange2d,
    Lighting2d, LightingRaster2d, LightingSnap2d, LocalLightOptics2d, Msaa2d, OccluderPolygon2d,
    PointLight2d, SelfShadow2d, SpotLight2d, TilemapOccluderSource2d, Unlit2d,
};
pub use material::{Material2dCodecError, Material2dData, Material2dParameter, Material2dProof};
pub use mesh2d::Mesh2dSource;
pub use multi_mesh_2d::{
    Aabb2d, MultiMesh2d, MultiMesh2dInstance, MultiMesh2dInstances, MultiMesh2dInstancesError,
};
pub use multi_mesh_batch::{MultiMesh2dBatch, MultiMeshBatch};
pub use nara_asset::{AlphaMode, BlendMode, RenderImage2d, TextureRef};
pub use nara_core::RenderLayerMask;
pub use nara_render_settings::{
    BloomMode, BloomSettings, ChromaticAberrationSettings, ColorGradingLut, ColorGradingLutError,
    ColorGradingSettings, FilmGrainSettings, FxaaSettings, HdrSettings, LensDistortionSettings,
    LutDomain, RenderQualityTier, ScreenFadeSettings, SharpenSettings, ToneMapping,
    VignetteSettings,
};
pub use nara_sprite_anim::TextureRegion;
pub use particles::{
    EmissionBatch, EmissionShape2d, EmissionState, LifetimeRamp, MAX_PARTICLES_PER_EMITTER_2D,
    ParticleClock2d, ParticleColorRamp2d, ParticleColorStop2d, ParticleEmitter2d,
    ParticleEmitterConfig, ParticleEmitterError, ParticleRange2d, ParticleSizeRamp2d,
    ParticleSizeStop2d, RampLerp,
};
pub use projection3d::CameraProjection;
pub use skeleton2d::{
    Bone2d, MeshSkin2d, Skeleton2d, Skeleton2dError, Skeleton2dInspectionReport, Skeleton2dSocket,
    SkeletonEntity2d, SkinWeight2d, VertexWeightIssue,
};
pub use sprite::SpriteAnchor;

pub mod prelude {
    pub use nara_asset::AssetSlot;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, nara_ecs::SystemSet)]
pub struct VfxSimulationSet;

macro_rules! render_components {
    ($visit:ident) => {
        $visit!(
            RenderLayers,
            CanvasGroup2d,
            ClipMask2d,
            BackBufferCopy2d,
            BackBufferSprite2d,
            SpriteMask2d,
            SpriteMaskReceiver2d,
            MultiMesh2d,
            MaterialParameterOverrides,
            Unlit2d,
            Pickable2d,
            PointLight2d,
            DirectionalLight2d,
            SpotLight2d,
            Lighting2d,
            Gi2dSettings,
            SplineTerrain2d,
            SdfShape2d,
            LightOccluder2d,
            LightInfluence2d,
            LightReceiver2d,
            LightOccluderOptions2d,
            LocalLightOptics2d,
            LightSurface2d,
            Emissive2d,
            LightingRaster2d,
            LightTransmittance2d,
            TilemapOccluderSource2d,
            ParallaxLayer2d,
            Trail2d,
            ParticleEmitter2d,
            GpuParticleEmitter2d,
            Mesh2dSource,
            Skeleton2d,
            Bone2d,
            MeshSkin2d,
            HdrSettings,
            SharpenSettings,
            BloomSettings,
            VignetteSettings,
            ScreenFadeSettings,
            FxaaSettings,
            ColorGradingSettings,
            LensDistortionSettings,
            ChromaticAberrationSettings,
            FilmGrainSettings,
            AtmosphereSettings,
        )
    };
}

/// Optional 2D shadow schemas for tools. Pair with `register_render_visibility_schemas`
/// on the runtime side. These extend the fixed built-in catalog only on request.
pub fn render_visibility_schemas()
-> Result<Vec<nara_reflect::ComponentSchema>, nara_reflect::ComponentCodecError> {
    use nara_reflect::Schema as _;
    Ok(vec![
        LightShadow2d::type_schema()?,
        LightOccluderShape2d::type_schema()?,
    ])
}

/// Registers the components in [`render_visibility_schemas`] for reflection and native scenes.
/// Returns a `MissingRegistry` registration error when neither registry is installed.
#[cfg(feature = "runtime")]
pub fn register_render_visibility_schemas(
    app: &mut nara_app::App,
) -> Result<(), Box<nara_scene::SceneError>> {
    use nara_scene::register_builtin_scene_component;
    if !has_visibility_registry(app) {
        return Err(Box::new(nara_scene::SceneError::from(
            nara_reflect::SchemaRegistrationError::MissingRegistry,
        )));
    }
    register_builtin_scene_component::<LightShadow2d>(app)?;
    register_builtin_scene_component::<LightOccluderShape2d>(app)?;
    Ok(())
}

#[cfg(feature = "runtime")]
fn has_visibility_registry(app: &nara_app::App) -> bool {
    nara_reflect::component_registry(app.world()).is_some()
        || app.world().contains_resource::<nara_scene::SceneRegistry>()
}

#[cfg(feature = "runtime")]
pub const RENDER_VISIBILITY_PLUGIN_ID: nara_app::PluginId =
    nara_app::PluginId::new("nara.render.visibility");

/// Opts into 2D shadow visibility schemas. Install reflection or scene loading before startup.
#[cfg(feature = "runtime")]
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderVisibilityPlugin;

#[cfg(feature = "runtime")]
impl nara_app::Plugin for RenderVisibilityPlugin {
    fn declaration() -> &'static nara_app::PluginDeclaration {
        const DECLARATION: nara_app::PluginDeclaration = nara_app::PluginDeclaration::new(
            RENDER_VISIBILITY_PLUGIN_ID,
            nara_app::PluginCategory::Core,
        )
        .with_rollback_compatibility(nara_app::RollbackCompatibility::Deterministic);
        &DECLARATION
    }

    fn build(&self, app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        if has_visibility_registry(app) {
            Self::register(app)?;
        }
        Ok(())
    }

    fn finish(&self, app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        Self::register(app)
    }
}

#[cfg(feature = "runtime")]
impl RenderVisibilityPlugin {
    fn register(app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        register_render_visibility_schemas(app).map_err(|error| {
            nara_app::PluginError::SetupFailed {
                plugin: RENDER_VISIBILITY_PLUGIN_ID,
                message: error.to_string(),
            }
        })
    }
}

/// Returns the shared and 2D built-in schema catalog for rendering and authored gameplay data.
pub fn builtin_render_data_schemas()
-> Result<Vec<nara_reflect::ComponentSchema>, nara_reflect::ComponentCodecError> {
    use nara_reflect::Schema as _;

    macro_rules! schemas {
        ($($component:ty,)*) => { Ok(vec![$(<$component>::type_schema()?),*]) };
    }
    render_components!(schemas)
}

/// Registers the shared and 2D built-in schemas with reflection and native scene loading when installed.
#[cfg(feature = "runtime")]
pub fn register_render_data_schemas(
    app: &mut nara_app::App,
) -> Result<(), Box<nara_scene::SceneError>> {
    use nara_scene::register_builtin_scene_component;

    macro_rules! register {
        ($($component:ty,)*) => {{ $(register_builtin_scene_component::<$component>(app)?;)* }};
    }
    render_components!(register);
    asset_links::register(app).map_err(nara_scene::SceneError::from)?;
    nara_scene::register_scene_dependency_kinds(app, |settings: &ColorGradingSettings, visit| {
        for (field, product) in ["lut", "secondary_lut"]
            .into_iter()
            .zip(settings.lut_products())
        {
            if let Some(product) = product {
                visit(field, product, nara_asset::NpakEntryKind::Image);
            }
        }
    })
    .map_err(nara_scene::SceneError::from)?;
    nara_scene::register_scene_dependency_kinds(app, |settings: &AtmosphereSettings, visit| {
        if let Some(product) = settings.lut.as_ref().and_then(|v| v.image().product_ref()) {
            visit("lut", product, nara_asset::NpakEntryKind::Image);
        }
    })
    .map_err(nara_scene::SceneError::from)?;
    Ok(())
}

#[cfg(feature = "runtime")]
pub const RENDER_DATA_PLUGIN_ID: nara_app::PluginId = nara_app::PluginId::new("nara.render.data");

/// Registers the shared and 2D built-in schemas with any installed reflection or scene registry.
#[cfg(feature = "runtime")]
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderDataPlugin;

#[cfg(feature = "runtime")]
impl nara_app::Plugin for RenderDataPlugin {
    fn declaration() -> &'static nara_app::PluginDeclaration {
        const DECLARATION: nara_app::PluginDeclaration =
            nara_app::PluginDeclaration::new(RENDER_DATA_PLUGIN_ID, nara_app::PluginCategory::Core)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::Deterministic);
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

#[cfg(test)]
mod catalog_tests {
    #[test]
    fn builtin_render_data_schemas_contain_exact_shared_and_2d_set_with_zero_3d_components() {
        let schemas = super::builtin_render_data_schemas().unwrap();
        assert_eq!(schemas.len(), 47);
        for schema in &schemas {
            let id = schema.id().as_str();
            assert!(
                !id.ends_with("3d")
                    && !id.contains("3d")
                    && !matches!(
                        id,
                        "nara.NotShadowCaster"
                            | "nara.NotShadowReceiver"
                            | "nara.NotDecalReceiver"
                            | "nara.ProceduralSky"
                            | "nara.GtaoSettings"
                            | "nara.SsilSettings"
                            | "nara.SscsSettings"
                            | "nara.DepthOfFieldSettings"
                            | "nara.MotionBlurSettings"
                            | "nara.SsrSettings"
                            | "nara.TaaSettings"
                            | "nara.TemporalUpscaler"
                    ),
                "unexpected 3D component schema leaked into nara_render_data: {id}"
            );
        }
        let visibility = super::render_visibility_schemas().unwrap();
        assert_eq!(visibility.len(), 2);
        assert!(
            visibility
                .iter()
                .all(|schema| !schema.id().as_str().contains("Decal")
                    && !schema.id().as_str().contains("3d"))
        );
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
    fn render_settings_use_v1_schemas_in_the_builtin_catalog() {
        use nara_reflect::ComponentSchemaVersion;

        let schemas = super::builtin_render_data_schemas().unwrap();
        for schema in [
            super::Gi2dSettings::type_schema().unwrap(),
            super::SdfShape2d::type_schema().unwrap(),
            super::SplineTerrain2d::type_schema().unwrap(),
            super::HdrSettings::type_schema().unwrap(),
            super::SharpenSettings::type_schema().unwrap(),
            super::BloomSettings::type_schema().unwrap(),
            super::VignetteSettings::type_schema().unwrap(),
            super::ScreenFadeSettings::type_schema().unwrap(),
            super::FxaaSettings::type_schema().unwrap(),
            super::ColorGradingSettings::type_schema().unwrap(),
            super::LensDistortionSettings::type_schema().unwrap(),
            super::ChromaticAberrationSettings::type_schema().unwrap(),
            super::FilmGrainSettings::type_schema().unwrap(),
        ] {
            assert_eq!(schema.version, ComponentSchemaVersion(1));
            assert!(schemas.contains(&schema));
        }
    }

    #[test]
    fn directional_light_is_builtin_and_registered_by_render_data_plugin() {
        let schema = super::DirectionalLight2d::type_schema().unwrap();
        assert!(
            super::builtin_render_data_schemas()
                .unwrap()
                .contains(&schema)
        );
        let mut app = App::new();
        app.add_plugins((ComponentRegistryPlugin, super::RenderDataPlugin))
            .unwrap();
        let registry = nara_reflect::component_registry(app.world()).unwrap();
        assert_eq!(
            registry.get(super::DirectionalLight2d::COMPONENT_ID),
            Some(&schema)
        );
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
