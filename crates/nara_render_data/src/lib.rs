//! Headless, GPU- and window-free rendering and gameplay authoring components.
//!
//! `nara_render_data` sits above `nara_scene` and uses `nara_animation` for runtime camera cuts.
//! It stays free of `wgpu`, `winit`, `nara_window`, `nara_render_core`, and native audio/input
//! device crates. GPU renderers and headless tooling (`nara_project`, `nara_editor_core`) share
//! exact Rust component identities from this crate.

pub mod animation;
pub mod atmosphere3d;
mod audio_occlusion3d;
mod auto_exposure3d;
mod camera_blend;
mod canvas_group_2d;
mod components2d;
mod components3d;
pub mod geometry;
mod gpu_particle_playback;
mod gpu_particles2d;
pub mod gpu_particles3d;
mod heightfield_sources;
mod layers;
mod lighting2d;
mod lighting3d;
mod lightmap3d;
mod material;
pub mod mesh2d;
mod mesh3d;
mod model_instance;
mod multi_mesh_2d;
mod multi_mesh_3d;
mod particles;
mod pose3d;
mod post_process3d;
mod projection3d;
mod reflection_capture3d;
pub mod retarget3d;
mod skeleton2d;
mod skin3d;
mod sprite;
pub mod virtual_camera3d;
mod volumetric_fog3d;
pub mod wind3d;
pub mod world3d;
mod world_ui;

pub use atmosphere3d::{AtmosphericSky3d, DayNightClock, DayNightCycle3d, DayNightSample};
pub use audio_occlusion3d::AudioOcclusionProbe3d;
pub use auto_exposure3d::AutoExposure3d;
pub use camera_blend::CameraBlendState;
pub use canvas_group_2d::{CanvasBlendMode2d, CanvasGroup2d, ClipMask2d};
pub use gpu_particle_playback::{
    GpuParticleDimension, GpuParticlePlayback, GpuParticlePlaybackMode,
};
pub use gpu_particles2d::{
    GpuParticleEmitter2d, GpuParticleSpawnShape2d, MAX_GPU_PARTICLES_PER_EMITTER_2D,
};
pub use gpu_particles3d::{GpuParticleEmitter3d, GpuParticleSpawnShape3d, VfxBlendMode};
pub use heightfield_sources::{
    FoliageField3dSource, FoliageSettings3d, Terrain3dSource, TerrainLayer3d, TerrainSettings3d,
};
pub use lightmap3d::{
    IrradianceProbe3d, IrradianceSh3d, Lightmap3d, Lightmap3dSource, LightmapAtlas3d,
    LightmapAtlasError, LightmapUvRect, LightmapUvSet,
};
#[cfg(feature = "runtime")]
pub use mesh3d::resolve_image_product;
pub use mesh3d::{
    MorphTargetNames3d, MorphWeightByNameError, SkinnedMesh, SkinnedMeshError, Skybox,
    set_weight_by_name,
};
pub use model_instance::ModelInstance3d;
pub use multi_mesh_2d::{
    Aabb2d, MultiMesh2d, MultiMesh2dInstance, MultiMesh2dInstances, MultiMesh2dInstancesError,
};
pub use multi_mesh_3d::{
    MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, MultiMesh3dInstancesError,
};
pub use nara_asset::{AlphaMode, BlendMode, RenderImage2d, TextureRef};
pub use nara_render_settings::{
    BloomMode, BloomSettings, ColorGradingLut, ColorGradingLutError, ColorGradingSettings,
    FxaaSettings, HdrSettings, LutDomain, OutlineSettings3d, ScreenFadeSettings, SharpenSettings,
    ToneMapping, VignetteSettings,
};
pub use nara_scene::render_assets::{Mesh3d, StandardMaterial};
pub use pose3d::{
    BoneSocket, BoneSocketTarget, FabrikIk3d, IkPole3d, LookAtIk3d, PoseEntity3d, SpringBone3d,
    SpringCollider3d, TwoBoneIk3d,
};
pub use post_process3d::{
    DepthOfFieldSettings, MotionBlurSettings, MotionVectors3d, SsrSettings, TaaSettings,
    TemporalJitter3d,
};
pub use projection3d::Projection3d;
pub use reflection_capture3d::{
    ReflectionCapture3d, ReflectionCaptureError, ReflectionCaptureMode,
};
pub use retarget3d::{
    AnimationRetargetMap, BoneRetargetRule, HumanoidBone, RetargetRootMotion, RetargetTwist,
};
pub use skeleton2d::{Bone2d, MeshSkin2d, Skeleton2d, SkeletonEntity2d, SkinWeight2d};
pub use skin3d::{MeshSkin3d, MeshSkinError};
pub use volumetric_fog3d::{
    FogGridDimensions, FogVolume3d, FogVolumeBlend3d, FogVolumeShape3d, VolumetricFog3d,
};
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, nara_ecs::SystemSet)]
pub struct VfxSimulationSet;

pub use components2d::{
    CameraBounds2d, CameraFraming2d, CameraRig2d, CameraShake2d, ParallaxLayer2d, Pickable2d,
    Trail2d,
};
pub use components3d::{
    CameraShake3d, EnvironmentSettings3d, GtaoSettings, LodGroup3d, LodLevel3d, LodSettings3d,
    MaterialInstanceData3d, NotShadowCaster, NotShadowReceiver, OrbitCamera3d, Outline3d,
    ProceduralSky, ShadowLodPolicy, SpringArm3d, SpringArmSweep3d,
};
pub use layers::RenderLayers;
pub use lighting2d::{LightOccluder2d, Lighting2d, PointLight2d, SpotLight2d, Unlit2d};
pub use lighting3d::{
    AreaLight3d, AreaLightRect3d, CookieAtlasLayout, CookieAtlasLimits, CookieAtlasRegion,
    CookiePixels, LightCookie3d,
};
pub use material::{SpriteMaterialCodecError, SpriteMaterialData};
pub use mesh2d::Mesh2dSource;
pub use nara_core::RenderLayerMask;
pub use particles::{
    EmissionShape2d, MAX_PARTICLES_PER_EMITTER_2D, ParticleClock2d, ParticleColorRamp2d,
    ParticleColorStop2d, ParticleEmitter2d, ParticleEmitterConfig, ParticleEmitterError,
    ParticleRange2d, ParticleSizeRamp2d, ParticleSizeStop2d,
};
pub use sprite::{SpriteAnchor, TextureRegion};
pub use virtual_camera3d::{CameraBrain3d, VirtualCamera3d};
pub use wind3d::WorldWind3d;
mod global_shader_params;
pub use global_shader_params::GlobalShaderParams;
pub use world_ui::{WorldUi3d, WorldUiBillboard, WorldUiResolution, WorldUiSource};
pub use world3d::{
    InteractorShape3d, OceanSpectrumConfig, VolumetricClouds3d, VolumetricGodrays3d, Water3d,
    WaterFloater3d, WaterSurfaceSample, WaterWaveModel, WorldInteractor3d,
};

macro_rules! render_components {
    ($visit:ident) => {
        $visit!(
            RenderLayers,
            CanvasGroup2d,
            ClipMask2d,
            MultiMesh2d,
            MultiMesh3d,
            AreaLight3d,
            LightCookie3d,
            ReflectionCapture3d,
            MaterialInstanceData3d,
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
            CameraFraming2d,
            CameraRig2d,
            CameraShake2d,
            CameraShake3d,
            ParticleEmitter2d,
            GpuParticleEmitter2d,
            Mesh2dSource,
            Skeleton2d,
            Bone2d,
            MeshSkin2d,
            LodGroup3d,
            LodSettings3d,
            Outline3d,
            ProceduralSky,
            GtaoSettings,
            HdrSettings,
            SharpenSettings,
            BloomSettings,
            VignetteSettings,
            ScreenFadeSettings,
            FxaaSettings,
            ColorGradingSettings,
            OutlineSettings3d,
            MotionVectors3d,
            TemporalJitter3d,
            DepthOfFieldSettings,
            MotionBlurSettings,
            SsrSettings,
            TaaSettings,
            VolumetricFog3d,
            FogVolume3d,
            EnvironmentSettings3d,
            OrbitCamera3d,
            SpringArm3d,
            WorldUi3d,
            AtmosphericSky3d,
            DayNightCycle3d,
            AutoExposure3d,
            WorldWind3d,
            GpuParticleEmitter3d,
            Water3d,
            VolumetricClouds3d,
            VolumetricGodrays3d,
            WorldInteractor3d,
            WaterFloater3d,
            Terrain3dSource,
            FoliageField3dSource,
            VirtualCamera3d,
            CameraBrain3d,
            TwoBoneIk3d,
            LookAtIk3d,
            BoneSocket,
            FabrikIk3d,
            SpringBone3d,
            SpringCollider3d,
            AnimationRetargetMap,
            AudioOcclusionProbe3d,
            Lightmap3dSource,
            LightmapAtlas3d,
            IrradianceProbe3d,
        )
    };
}

/// Returns the shared built-in schema catalog for rendering and authored gameplay data.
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
    nara_scene::register_scene_dependency_kinds(app, |settings: &ColorGradingSettings, visit| {
        if let Some(product) = settings.lut_product() {
            visit("lut", product, nara_asset::NpakEntryKind::Image);
        }
    })
    .map_err(nara_scene::SceneError::from)?;
    Ok(())
}

#[cfg(feature = "runtime")]
pub const RENDER_DATA_PLUGIN_ID: nara_app::PluginId = nara_app::PluginId::new("nara.render.data");

/// Registers the shared built-in schemas with any installed reflection or scene registry.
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

/// Dimension-independent camera effect math shared by the runtime renderers.
#[cfg(feature = "runtime")]
pub mod camera_effects {
    use nara_animation::timeline::{TimelineCameraCutEvent, TimelineTarget};
    use nara_ecs::{
        Entity, Local, Query, Res, SystemParam,
        bevy_ecs::message::{MessageCursor, Messages},
    };
    use nara_scene::{Name, SceneMember};

    pub use crate::camera_blend::CameraBlendState;

    /// Reads timeline cuts when the application has installed their message resource.
    #[derive(SystemParam)]
    pub struct CameraCutReader<'w, 's> {
        messages: Option<Res<'w, Messages<TimelineCameraCutEvent>>>,
        cursor: Local<'s, MessageCursor<TimelineCameraCutEvent>>,
        members: Query<'w, 's, &'static SceneMember>,
    }

    impl CameraCutReader<'_, '_> {
        pub fn for_each(&mut self, mut handle: impl FnMut(CameraCut<'_>)) {
            if let Some(messages) = &self.messages {
                for event in self.cursor.read(messages) {
                    handle(CameraCut {
                        event,
                        member: self.members.get(event.entity).ok(),
                    });
                }
            }
        }
    }

    pub struct CameraCut<'a> {
        event: &'a TimelineCameraCutEvent,
        member: Option<&'a SceneMember>,
    }

    impl CameraCut<'_> {
        pub fn matches(
            &self,
            entity: Entity,
            name: Option<&Name>,
            member: Option<&SceneMember>,
        ) -> bool {
            if let Some(resolved) = self.event.camera {
                return resolved == entity;
            }
            match &self.event.marker.camera {
                TimelineTarget::SelfEntity => self.event.entity == entity,
                TimelineTarget::Named(target) => {
                    self.member.is_none_or(|scene| Some(scene) == member)
                        && name.is_some_and(|name| name.as_str() == target)
                }
                TimelineTarget::EntityUuid(_) => false,
            }
        }

        pub const fn duration(&self) -> f32 {
            self.event.marker.blend_secs
        }
    }

    /// Live impulse amplitude shared by the 2D and 3D shake components.
    #[derive(Debug, Default)]
    pub struct CameraTrauma {
        initial: Option<f32>,
        value: f32,
        suppress_first_initial: bool,
    }

    impl CameraTrauma {
        pub const fn get(&self) -> f32 {
            self.value
        }

        pub fn set(&mut self, value: f32) {
            self.value = if value.is_nan() {
                0.0
            } else {
                value.clamp(0.0, 1.0)
            };
        }

        pub fn add(&mut self, impulse: f32) {
            if impulse.is_finite() && impulse > 0.0 {
                self.set(self.value + impulse);
            }
        }

        pub fn clear(&mut self, initial: f32) {
            self.initial = Some(finite_nonnegative(initial).min(1.0));
            self.suppress_first_initial = false;
            self.value = 0.0;
        }

        /// Clears live trauma and suppresses any not-yet-admitted initial impulse.
        pub fn reset(&mut self) {
            self.value = 0.0;
            if self.initial.is_none() {
                self.suppress_first_initial = true;
            }
        }

        /// Returns squared trauma for this frame and then consumes the elapsed decay.
        pub fn advance(&mut self, initial: f32, decay: f32, delta: f32) -> f32 {
            let initial = finite_nonnegative(initial).min(1.0);
            if self.initial.is_none() && self.suppress_first_initial {
                self.initial = Some(initial);
                self.suppress_first_initial = false;
            } else if self.initial.replace(initial) != Some(initial) {
                self.add(initial);
            }
            let strength = self.value * self.value;
            self.set(self.value - finite_nonnegative(decay) * finite_nonnegative(delta));
            strength
        }
    }

    pub fn finite_nonnegative(value: f32) -> f32 {
        if value.is_finite() {
            value.max(0.0)
        } else {
            0.0
        }
    }

    /// Deterministic value noise with smooth joins at integer lattice coordinates.
    #[derive(Debug, Clone, Copy)]
    pub struct CameraShakeNoise(pub u32);

    impl CameraShakeNoise {
        pub fn sample_1d(self, phase: f64) -> f32 {
            let (x, weight) = lattice(phase);
            self.line(x, 0, weight) as f32
        }

        pub fn sample_3d(self, phase: [f64; 3]) -> f32 {
            let [(x, x_weight), (y, y_weight), (z, z_weight)] = phase.map(lattice);
            let plane = |z: u32| {
                let row = |y: u32| {
                    let salt = y.wrapping_mul(0x9e37_79b9) ^ z.wrapping_mul(0x85eb_ca6b);
                    self.line(x, salt, x_weight)
                };
                row(y) * (1.0 - y_weight) + row(y.wrapping_add(1)) * y_weight
            };
            (plane(z) * (1.0 - z_weight) + plane(z.wrapping_add(1)) * z_weight) as f32
        }

        fn line(self, x: u32, salt: u32, weight: f64) -> f64 {
            let value = |x| {
                let mut bits: u32 = x ^ salt ^ self.0;
                bits = (bits ^ (bits >> 16)).wrapping_mul(0x7feb_352d);
                bits = (bits ^ (bits >> 15)).wrapping_mul(0x846c_a68b);
                f64::from(bits ^ (bits >> 16)) * (2.0 / f64::from(u32::MAX)) - 1.0
            };
            value(x) * (1.0 - weight) + value(x.wrapping_add(1)) * weight
        }
    }

    fn lattice(phase: f64) -> (u32, f64) {
        let phase = if phase.is_finite() { phase } else { 0.0 };
        let phase = phase.rem_euclid(4_294_967_296.0);
        let t = phase.fract();
        // Quintic interpolation keeps the first and second derivatives continuous.
        (
            phase.floor() as u32,
            t * t * t * (t * (t * 6.0 - 15.0) + 10.0),
        )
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
    fn camera_settings_use_v1_schemas_in_the_builtin_catalog() {
        use nara_reflect::ComponentSchemaVersion;

        let schemas = super::builtin_render_data_schemas().unwrap();
        for schema in [
            super::CameraFraming2d::type_schema().unwrap(),
            super::CameraShake3d::type_schema().unwrap(),
            super::HdrSettings::type_schema().unwrap(),
            super::SharpenSettings::type_schema().unwrap(),
            super::BloomSettings::type_schema().unwrap(),
            super::VignetteSettings::type_schema().unwrap(),
            super::ScreenFadeSettings::type_schema().unwrap(),
            super::FxaaSettings::type_schema().unwrap(),
            super::ColorGradingSettings::type_schema().unwrap(),
            super::AutoExposure3d::type_schema().unwrap(),
            super::TaaSettings::type_schema().unwrap(),
            super::SsrSettings::type_schema().unwrap(),
            super::DepthOfFieldSettings::type_schema().unwrap(),
            super::MotionBlurSettings::type_schema().unwrap(),
            super::OutlineSettings3d::type_schema().unwrap(),
        ] {
            assert_eq!(schema.version, ComponentSchemaVersion(1));
            assert!(schemas.contains(&schema));
        }
    }

    #[test]
    fn seeded_3d_noise_is_bounded_and_smooth_at_lattice_boundaries() {
        let noise = super::camera_effects::CameraShakeNoise(42);
        let point = [1.0, 2.0, 3.0];
        let sample = noise.sample_3d(point);
        assert!((-1.0..=1.0).contains(&sample));
        assert_ne!(
            sample,
            super::camera_effects::CameraShakeNoise(43).sample_3d(point)
        );
        for axis in 0..3 {
            let mut near = point;
            for step in [-0.001, 0.001] {
                near[axis] = point[axis] + step;
                assert!((noise.sample_3d(near) - sample).abs() < 1e-6);
            }
            near[axis] = point[axis] + 0.5;
            assert_ne!(noise.sample_3d(near), sample);
        }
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
