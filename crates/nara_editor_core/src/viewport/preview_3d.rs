//! UI-independent 3D editor viewport preview mode and runtime-parity reporting.
//!
//! Keeps implicit studio fill lighting, proxied geometry, play-only 3D components,
//! and pending/missing asset products explicit so creators can audit what differs
//! between the static 3D editor viewport and the authored runtime camera view.

use std::collections::{BTreeMap, HashMap};

use nara_asset::AssetProductRef;
use nara_core::EntityUuid;
use nara_reflect::Schema as _;
use nara_render_data::{
    AmbientCubeGrid3d, AreaLight3d, AtmosphericSky3d, AutoExposure3d, BloomSettings,
    CloudWeatherMap3d, ColorGradingSettings, DayNightCycle3d, DdgiVolume3d, DepthOfFieldSettings,
    EnvironmentSettings3d, FogVolume3d, FoliageField3dSource, FxaaSettings, GiDirtyRegion3d,
    GiEmissiveProxy3d, GpuParticleEmitter3d, GtaoSettings, HdrSettings, HeroCloudVolume3d,
    InkCreaseSettings3d, IrradianceProbe3d, LightCookie3d, Lightmap3dSource, LightmapAtlas3d,
    LodGroup3d, LodSettings3d, MaterialInstanceData3d, Mesh3d, MotionBlurSettings, MotionVectors3d,
    MultiMesh3d, NotShadowCaster, NotShadowReceiver, Outline3d, OutlineSettings3d,
    PainterlySettings3d, Pickable3d, PortalLink3d, PortalRoom3d, ProceduralSky,
    ReflectionCapture3d, RenderLayers, RenderQualityTier, River3d, ScreenFadeSettings,
    SharpenSettings, SscsSettings, SsilSettings, SsrSettings, StandardMaterial,
    SurfaceAccumulation3d, TaaSettings, TemporalJitter3d, Terrain3dSource, VignetteSettings,
    VolumetricClouds3d, VolumetricFog3d, VolumetricGodrays3d, Water3d, WaterFloater3d,
    WorldInteractor3d, WorldUi3d,
};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity},
    components::{
        AmbientLight, AudioListener3d, AudioReverbZone3d, AudioVelocity3d, Billboard3dSource,
        Camera3dSource, Collider3dSource, Decal3dSource, DirectionalLight, EnvironmentMapSource,
        Fog3dSource, ModelScene3dSource, ParticleEmitter3dSource, PointLight, Projection3dSource,
        ReflectionProbe3dSource, RigidBody3d, Sensor3d, SkyboxSource, SpatialAudio3d, Spline3d,
        SpotLight, Trail3dSource,
    },
    spatial::{MorphWeights3d, Transform3d, Visibility, WorldWind3d},
};

/// Selects whether the 3D editor viewport renders through the orbital Studio camera
/// with authoring helpers or through the scene's active authored runtime camera.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Preview3dViewMode {
    /// Default orbital/fly editor camera with gizmos, grid, and implicit fill light when unlit.
    #[default]
    Studio,
    /// Authored runtime camera preview with implicit studio fill and editor gizmos suppressed.
    GameCamera,
}

impl Preview3dViewMode {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Studio => "Studio",
            Self::GameCamera => "Game Cam",
        }
    }

    #[must_use]
    pub const fn is_game_camera(self) -> bool {
        matches!(self, Self::GameCamera)
    }

    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::Studio => Self::GameCamera,
            Self::GameCamera => Self::Studio,
        }
    }
}

/// Resolution state of the active 3D authored camera for Game-Camera preview parity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Preview3dCameraStatus {
    /// An authored `nara.Camera3dSource` entity is active (lowest `order`, tie-broken by entity ID).
    AuthoredEntity {
        entity: EntityUuid,
        name: String,
        order: i32,
    },
    /// A camera node embedded inside an authored `nara.ModelScene3dSource` with `enable_cameras: true`.
    ModelEmbedded {
        entity: EntityUuid,
        model_node: EntityUuid,
        name: String,
    },
    /// No enabled visible 3D camera was resolved in the scene.
    NoAuthoredCamera { reason: String },
}

impl Default for Preview3dCameraStatus {
    fn default() -> Self {
        Self::NoAuthoredCamera {
            reason: "No authored Camera3dSource or enabled model camera in scene".to_owned(),
        }
    }
}

impl Preview3dCameraStatus {
    #[must_use]
    pub const fn active_entity(&self) -> Option<EntityUuid> {
        match self {
            Self::AuthoredEntity { entity, .. } | Self::ModelEmbedded { entity, .. } => {
                Some(*entity)
            }
            Self::NoAuthoredCamera { .. } => None,
        }
    }

    #[must_use]
    pub const fn has_camera(&self) -> bool {
        !matches!(self, Self::NoAuthoredCamera { .. })
    }

    #[must_use]
    pub fn summary(&self) -> String {
        match self {
            Self::AuthoredEntity { name, order, .. } => {
                if name.trim().is_empty() {
                    format!("Camera3dSource (order {order})")
                } else {
                    format!("{name} (order {order})")
                }
            }
            Self::ModelEmbedded { name, .. } => {
                if name.trim().is_empty() {
                    "Model camera".to_owned()
                } else {
                    format!("{name} (model)")
                }
            }
            Self::NoAuthoredCamera { reason } => format!("No authored camera ({reason})"),
        }
    }
}

/// How an authored 3D component participates in the 3D editor preview viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Preview3dSupportLevel {
    /// Hydrated directly into the 3D preview ECS world and rendered live.
    Supported,
    /// Visualized as an editor proxy/overlay; full behavior runs in Play.
    ProxyOrOverlay,
    /// Authored, saved, and cooked, but intentionally not executed in the static 3D editor preview.
    PlayOnly,
}

/// Static declaration of how one authored 3D component participates in the 3D scene viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preview3dCapability {
    pub component_id: &'static str,
    pub support: Preview3dSupportLevel,
    pub reason: &'static str,
}

/// One skipped/play-only 3D component observed in a scene document, grouped across its entities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview3dSkippedEntry {
    pub component_id: String,
    pub entity_ids: Vec<EntityUuid>,
    pub support: Preview3dSupportLevel,
    pub reason: String,
}

/// One entity represented as a procedural clay/bounds proxy instead of an authored mesh or model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview3dProxyEntry {
    pub entity: EntityUuid,
    pub name: String,
    pub reason: String,
}

/// One 3D asset product referenced by the scene that is pending preparation or failed to load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview3dMissingProduct {
    pub entity: EntityUuid,
    pub product: AssetProductRef,
    pub kind: String,
    pub reason: String,
}

/// Live runtime additions provided by the editor's 3D preview world when constructing
/// a [`Preview3dParityReport`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Preview3dLiveObservations {
    pub camera: Option<Preview3dCameraStatus>,
    pub studio_fill_active: bool,
    pub authored_light_count: usize,
    pub model_light_count: usize,
    pub authored_camera_count: usize,
    pub model_camera_count: usize,
    pub proxies: Vec<Preview3dProxyEntry>,
    pub missing_products: Vec<Preview3dMissingProduct>,
}

/// Structured audit report comparing the 3D editor viewport against authored runtime expectations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview3dParityReport {
    pub view_mode: Preview3dViewMode,
    pub quality_tier: RenderQualityTier,
    pub camera: Preview3dCameraStatus,
    /// Whether implicit studio fill lighting is currently active in the preview world.
    /// Guaranteed to be `false` whenever `view_mode == Preview3dViewMode::GameCamera`.
    pub studio_fill_active: bool,
    pub authored_light_count: usize,
    pub model_light_count: usize,
    pub authored_camera_count: usize,
    pub model_camera_count: usize,
    pub proxies: Vec<Preview3dProxyEntry>,
    pub skipped_components: Vec<Preview3dSkippedEntry>,
    pub missing_products: Vec<Preview3dMissingProduct>,
}

impl Default for Preview3dParityReport {
    fn default() -> Self {
        Self {
            view_mode: Preview3dViewMode::Studio,
            quality_tier: RenderQualityTier::default(),
            camera: Preview3dCameraStatus::default(),
            studio_fill_active: false,
            authored_light_count: 0,
            model_light_count: 0,
            authored_camera_count: 0,
            model_camera_count: 0,
            proxies: Vec::new(),
            skipped_components: Vec::new(),
            missing_products: Vec::new(),
        }
    }
}

const UNKNOWN_3D_REASON: &str =
    "Not listed in the 3D editor preview capability manifest; evaluated in Play or project runtime";
const CUSTOM_SCRIPT_REASON: &str =
    "Custom or project component is not executed in the static 3D viewport; runs in Play";

const PREVIEW_3D_CAPABILITIES: &[Preview3dCapability] = &[
    // Live 3D preview ECS hydration.
    Preview3dCapability {
        component_id: Transform3d::COMPONENT_ID,
        support: Preview3dSupportLevel::Supported,
        reason: "3D local transform propagated into preview world space",
    },
    Preview3dCapability {
        component_id: Visibility::COMPONENT_ID,
        support: Preview3dSupportLevel::Supported,
        reason: "Hierarchy visibility propagated into the 3D preview",
    },
    Preview3dCapability {
        component_id: MorphWeights3d::COMPONENT_ID,
        support: Preview3dSupportLevel::Supported,
        reason: "Morph weights evaluated on instantiated preview meshes",
    },
    Preview3dCapability {
        component_id: ModelScene3dSource::COMPONENT_ID,
        support: Preview3dSupportLevel::Supported,
        reason: "Model scene hierarchy, meshes, materials, skinning, morphs, embedded lights, and cameras previewed live",
    },
    Preview3dCapability {
        component_id: Mesh3d::COMPONENT_ID,
        support: Preview3dSupportLevel::Supported,
        reason: "Standalone 3D mesh product rendered directly in the 3D preview",
    },
    Preview3dCapability {
        component_id: StandardMaterial::COMPONENT_ID,
        support: Preview3dSupportLevel::Supported,
        reason: "Authored PBR material applied to preview 3D meshes",
    },
    Preview3dCapability {
        component_id: Camera3dSource::COMPONENT_ID,
        support: Preview3dSupportLevel::Supported,
        reason: "Active authored camera pose, clear color, aspect ratio, and MSAA applied in Game Camera mode",
    },
    Preview3dCapability {
        component_id: Projection3dSource::COMPONENT_ID,
        support: Preview3dSupportLevel::Supported,
        reason: "Authored perspective FOV / orthographic height and clip planes applied in Game Camera mode",
    },
    Preview3dCapability {
        component_id: DirectionalLight::COMPONENT_ID,
        support: Preview3dSupportLevel::Supported,
        reason: "Installed as a live 3D directional light in the preview lighting pass",
    },
    Preview3dCapability {
        component_id: PointLight::COMPONENT_ID,
        support: Preview3dSupportLevel::Supported,
        reason: "Installed as a live 3D point light in the preview lighting pass",
    },
    Preview3dCapability {
        component_id: SpotLight::COMPONENT_ID,
        support: Preview3dSupportLevel::Supported,
        reason: "Installed as a live 3D spot light in the preview lighting pass",
    },
    Preview3dCapability {
        component_id: AmbientLight::COMPONENT_ID,
        support: Preview3dSupportLevel::Supported,
        reason: "Installed as live 3D ambient illumination in the preview lighting pass",
    },
    Preview3dCapability {
        component_id: SkyboxSource::COMPONENT_ID,
        support: Preview3dSupportLevel::Supported,
        reason: "Synced as preview skybox / gradient background",
    },
    Preview3dCapability {
        component_id: ProceduralSky::COMPONENT_ID,
        support: Preview3dSupportLevel::Supported,
        reason: "Synced as preview procedural sky gradient",
    },
    Preview3dCapability {
        component_id: NotShadowCaster::COMPONENT_ID,
        support: Preview3dSupportLevel::Supported,
        reason: "Shadow-caster exclusion synced onto preview meshes",
    },
    Preview3dCapability {
        component_id: NotShadowReceiver::COMPONENT_ID,
        support: Preview3dSupportLevel::Supported,
        reason: "Shadow-receiver exclusion synced onto preview meshes",
    },
    Preview3dCapability {
        component_id: RenderLayers::COMPONENT_ID,
        support: Preview3dSupportLevel::Supported,
        reason: "Render-layer mask synced onto preview meshes and Game Camera view",
    },
    Preview3dCapability {
        component_id: Outline3d::COMPONENT_ID,
        support: Preview3dSupportLevel::Supported,
        reason: "Selection outline mask supported by the 3D pass",
    },
    Preview3dCapability {
        component_id: OutlineSettings3d::COMPONENT_ID,
        support: Preview3dSupportLevel::Supported,
        reason: "Selection outline settings managed by the 3D viewport",
    },
    Preview3dCapability {
        component_id: GtaoSettings::COMPONENT_ID,
        support: Preview3dSupportLevel::Supported,
        reason: "GTAO ambient occlusion supported in the 3D pass",
    },
    // Editor proxies and overlays.
    Preview3dCapability {
        component_id: Collider3dSource::COMPONENT_ID,
        support: Preview3dSupportLevel::ProxyOrOverlay,
        reason: "Shown as a 3D collider wireframe or clay proxy; physics simulation runs in Play",
    },
    // Intentionally Play-only / runtime-host 3D components.
    Preview3dCapability {
        component_id: ParticleEmitter3dSource::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "CPU 3D particle simulation is paused in the static 3D viewport; runs in Play",
    },
    Preview3dCapability {
        component_id: GpuParticleEmitter3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "GPU 3D particle simulation is not registered in the static 3D viewport; runs in Play",
    },
    Preview3dCapability {
        component_id: Trail3dSource::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D motion trails require continuous runtime motion; runs in Play",
    },
    Preview3dCapability {
        component_id: Billboard3dSource::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D billboard hydration runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: Decal3dSource::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D decal projection runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: Fog3dSource::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Camera fog hydration runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: EnvironmentMapSource::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Environment IBL map hydration runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: EnvironmentSettings3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Environment IBL settings run in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: ReflectionProbe3dSource::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Reflection probe sampling runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: ReflectionCapture3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Reflection capture passes run in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: AreaLight3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Area light hydration runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: LightCookie3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Light cookie atlases run in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: Lightmap3dSource::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Baked lightmap binding runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: LightmapAtlas3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Baked lightmap atlas streaming runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: IrradianceProbe3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Irradiance probe sampling runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: SsilSettings::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Screen-space indirect lighting (GI) pass is not registered in the static 3D viewport; runs in Play",
    },
    Preview3dCapability {
        component_id: SscsSettings::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Screen-space contact shadows pass runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: DdgiVolume3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "DDGI global illumination volume pass is not registered in the static 3D viewport; runs in Play",
    },
    Preview3dCapability {
        component_id: GiDirtyRegion3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "GI dirty-region invalidation runs with DDGI in Play",
    },
    Preview3dCapability {
        component_id: GiEmissiveProxy3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "GI emissive proxies run with DDGI in Play",
    },
    Preview3dCapability {
        component_id: AmbientCubeGrid3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Ambient cube grid GI runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: HdrSettings::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Camera HDR tone-mapping post-process runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: BloomSettings::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Bloom post-process pass runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: TaaSettings::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Temporal anti-aliasing post-process pass runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: SsrSettings::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Screen-space reflections post-process pass runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: DepthOfFieldSettings::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Depth-of-field post-process pass runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: MotionBlurSettings::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Motion-blur post-process pass runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: MotionVectors3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Motion-vector velocity rendering runs with temporal post-process in Play",
    },
    Preview3dCapability {
        component_id: TemporalJitter3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Temporal jitter runs with TAA in Play",
    },
    Preview3dCapability {
        component_id: FxaaSettings::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "FXAA post-process pass runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: ColorGradingSettings::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Color-grading LUT post-process pass runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: SharpenSettings::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Sharpen post-process pass runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: VignetteSettings::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Vignette post-process pass runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: ScreenFadeSettings::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Screen-fade post-process pass runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: PainterlySettings3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Painterly stylized post-process pass runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: InkCreaseSettings3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Ink-crease stylized post-process pass runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: AutoExposure3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Auto-exposure adaptation runs continuously in Play",
    },
    Preview3dCapability {
        component_id: VolumetricFog3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Volumetric fog pass runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: FogVolume3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Local volumetric fog volumes run in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: AtmosphericSky3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Atmospheric scattering sky pass runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: DayNightCycle3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Day-night cycle progression runs in Play",
    },
    Preview3dCapability {
        component_id: VolumetricClouds3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Volumetric clouds pass runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: CloudWeatherMap3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Cloud weather map runs with volumetric clouds in Play",
    },
    Preview3dCapability {
        component_id: HeroCloudVolume3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Hero cloud volumes run with volumetric clouds in Play",
    },
    Preview3dCapability {
        component_id: VolumetricGodrays3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Volumetric godrays pass runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: Water3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Water surface simulation and shading run in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: River3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "River hydrology mesh rendering runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: WaterFloater3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Water buoyancy simulation runs in Play",
    },
    Preview3dCapability {
        component_id: WorldInteractor3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "World surface interactors run in Play",
    },
    Preview3dCapability {
        component_id: Terrain3dSource::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Terrain streaming and clipmap rendering run in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: FoliageField3dSource::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Procedural foliage instancing runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: SurfaceAccumulation3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Weather surface accumulation runs in Play",
    },
    Preview3dCapability {
        component_id: MultiMesh3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "MultiMesh3d instancing is driven by runtime game code; runs in Play",
    },
    Preview3dCapability {
        component_id: LodGroup3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Manual LOD group switching runs in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: LodSettings3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Per-camera LOD bias settings run in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: MaterialInstanceData3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Per-instance custom shader parameters run in Play",
    },
    Preview3dCapability {
        component_id: WorldUi3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "World-space 3D UI canvases render in the full runtime / Play host",
    },
    Preview3dCapability {
        component_id: PortalRoom3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Portal room visibility culling runs in Play",
    },
    Preview3dCapability {
        component_id: PortalLink3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Portal link visibility culling runs in Play",
    },
    Preview3dCapability {
        component_id: Pickable3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Runtime 3D picking policy applies in Play; editor uses viewport selection",
    },
    Preview3dCapability {
        component_id: Spline3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D spline path evaluation is driven by runtime consumers in Play",
    },
    Preview3dCapability {
        component_id: WorldWind3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "World wind force fields run in Play",
    },
    Preview3dCapability {
        component_id: RigidBody3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D rigid-body physics simulation runs in Play",
    },
    Preview3dCapability {
        component_id: Sensor3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D physics sensor overlap queries run in Play",
    },
    Preview3dCapability {
        component_id: AudioListener3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D spatial audio listening runs in Play",
    },
    Preview3dCapability {
        component_id: SpatialAudio3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D spatial audio playback runs in Play",
    },
    Preview3dCapability {
        component_id: AudioReverbZone3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D audio reverb zones run in Play",
    },
    Preview3dCapability {
        component_id: AudioVelocity3d::COMPONENT_ID,
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D Doppler velocity tracking runs in Play",
    },
    // External 3D gameplay/physics/camera-rig/nav components.
    Preview3dCapability {
        component_id: "nara.CameraRig3d",
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D camera rig follow and spring-arm damping run in Play",
    },
    Preview3dCapability {
        component_id: "nara.VirtualCamera3d",
        support: Preview3dSupportLevel::PlayOnly,
        reason: "Virtual 3D camera blending runs in Play",
    },
    Preview3dCapability {
        component_id: "nara.CameraBrain3d",
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D camera brain switching runs in Play",
    },
    Preview3dCapability {
        component_id: "nara.CameraShake3d",
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D camera shake impulses run in Play",
    },
    Preview3dCapability {
        component_id: "nara.Velocity3d",
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D rigid-body velocity integration runs in Play",
    },
    Preview3dCapability {
        component_id: "nara.PhysicsMaterial3d",
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D contact friction and restitution run in Play",
    },
    Preview3dCapability {
        component_id: "nara.Damping3d",
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D linear and angular damping run in Play",
    },
    Preview3dCapability {
        component_id: "nara.GravityScale3d",
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D gravity scaling runs in Play",
    },
    Preview3dCapability {
        component_id: "nara.LockedAxes3d",
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D physics axis locks run in Play",
    },
    Preview3dCapability {
        component_id: "nara.MassProperties3d",
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D physics mass properties run in Play",
    },
    Preview3dCapability {
        component_id: "nara.Dominance3d",
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D physics dominance groups run in Play",
    },
    Preview3dCapability {
        component_id: "nara.Ccd3d",
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D continuous collision detection runs in Play",
    },
    Preview3dCapability {
        component_id: "nara.CharacterController3d",
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D character controller kinematics run in Play",
    },
    Preview3dCapability {
        component_id: "nara.NavAgent3d",
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D navigation pathfinding and steering run in Play",
    },
    Preview3dCapability {
        component_id: "nara.NavObstacle3d",
        support: Preview3dSupportLevel::PlayOnly,
        reason: "3D dynamic navigation obstacles run in Play",
    },
];

/// Returns the canonical static capability manifest for the 3D editor scene preview.
#[must_use]
pub const fn preview_3d_capabilities() -> &'static [Preview3dCapability] {
    PREVIEW_3D_CAPABILITIES
}

/// Looks up one component's declared 3D editor preview support level and reason.
#[must_use]
pub fn preview_3d_capability(component_id: &str) -> Option<Preview3dCapability> {
    PREVIEW_3D_CAPABILITIES
        .iter()
        .copied()
        .find(|entry| entry.component_id == component_id)
}

fn is_2d_or_neutral_builtin(component_id: &str) -> bool {
    let Some(name) = component_id.strip_prefix("nara.") else {
        return false;
    };
    let stem = name.strip_suffix("Source").unwrap_or(name);
    stem.ends_with("2d")
        || matches!(
            name,
            "SpriteSource"
                | "SpriteAnimatorSource"
                | "TilemapSource"
                | "TileOrientations"
                | "ColliderSource"
                | "ColliderGeometrySource"
                | "AnimationSource"
                | "Tags"
                | "PrefabOrigin"
                | "PrefabMember"
                | "PrefabRootBindings"
                | "DespawnAfter"
                | "SpatialDiscontinuity"
        )
}

fn is_unknown_3d_builtin(component_id: &str) -> bool {
    let Some(name) = component_id.strip_prefix("nara.") else {
        return false;
    };
    if is_2d_or_neutral_builtin(component_id) {
        return false;
    }
    let stem = name.strip_suffix("Source").unwrap_or(name);
    stem.ends_with("3d")
}

fn is_custom_component(component_id: &str) -> bool {
    !component_id.starts_with("nara.")
}

fn collect_skipped_components(document: &SceneDocument) -> Vec<Preview3dSkippedEntry> {
    let mut skipped: BTreeMap<String, (Preview3dSupportLevel, String, Vec<EntityUuid>)> =
        BTreeMap::new();

    for entity in &document.entities {
        for component_id in entity.components.keys() {
            let id = component_id.as_str();
            if let Some(capability) = preview_3d_capability(id) {
                if capability.support == Preview3dSupportLevel::PlayOnly {
                    skipped
                        .entry(id.to_owned())
                        .or_insert_with(|| {
                            (capability.support, capability.reason.to_owned(), Vec::new())
                        })
                        .2
                        .push(entity.id);
                }
            } else if is_unknown_3d_builtin(id) {
                skipped
                    .entry(id.to_owned())
                    .or_insert_with(|| {
                        (
                            Preview3dSupportLevel::PlayOnly,
                            UNKNOWN_3D_REASON.to_owned(),
                            Vec::new(),
                        )
                    })
                    .2
                    .push(entity.id);
            } else if is_custom_component(id) {
                skipped
                    .entry(id.to_owned())
                    .or_insert_with(|| {
                        (
                            Preview3dSupportLevel::PlayOnly,
                            CUSTOM_SCRIPT_REASON.to_owned(),
                            Vec::new(),
                        )
                    })
                    .2
                    .push(entity.id);
            }
        }
    }

    skipped
        .into_iter()
        .map(
            |(component_id, (support, reason, entity_ids))| Preview3dSkippedEntry {
                component_id,
                entity_ids,
                support,
                reason,
            },
        )
        .collect()
}

fn has_component(entity: &SceneEntity, id: &str) -> bool {
    entity.components.keys().any(|key| key.as_str() == id)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VisibilityMemo {
    Unvisited,
    Visiting,
    Resolved(bool),
}

fn entity_visible_in_document(
    document: &SceneDocument,
    by_id: &HashMap<EntityUuid, usize>,
    memo: &mut [VisibilityMemo],
    chain: &mut Vec<usize>,
    start: usize,
) -> bool {
    if let VisibilityMemo::Resolved(visible) = memo[start] {
        return visible;
    }
    chain.clear();
    let mut index = start;
    let resolved = loop {
        match memo[index] {
            VisibilityMemo::Resolved(visible) => break visible,
            VisibilityMemo::Visiting => break true,
            VisibilityMemo::Unvisited => {
                memo[index] = VisibilityMemo::Visiting;
                chain.push(index);
            }
        }
        let entity = &document.entities[index];
        match entity.typed::<Visibility>().ok().flatten() {
            Some(Visibility::Hidden) => break false,
            Some(Visibility::Visible) => break true,
            Some(Visibility::Inherited) | None => {}
        }
        let Some(parent) = entity.parent.and_then(|id| by_id.get(&id).copied()) else {
            break true;
        };
        index = parent;
    };
    for node in chain.drain(..) {
        memo[node] = VisibilityMemo::Resolved(resolved);
    }
    resolved
}

impl Preview3dParityReport {
    /// Classifies play-only, unknown 3D, and custom components in a [`SceneDocument`]
    /// without recomputing visibility or camera/light parity summaries.
    #[must_use]
    pub fn skipped_components_for_document(document: &SceneDocument) -> Vec<Preview3dSkippedEntry> {
        collect_skipped_components(document)
    }

    /// Inspects a [`SceneDocument`] without a GPU or ECS world, producing a deterministic
    /// baseline 3D parity report.
    #[must_use]
    pub fn inspect_document(
        document: &SceneDocument,
        view_mode: Preview3dViewMode,
        quality_tier: RenderQualityTier,
    ) -> Self {
        let by_id: HashMap<EntityUuid, usize> = document
            .entities
            .iter()
            .enumerate()
            .map(|(index, entity)| (entity.id, index))
            .collect();
        let mut visibility_memo = vec![VisibilityMemo::Unvisited; document.entities.len()];
        let mut visibility_chain = Vec::new();

        let mut authored_light_count = 0usize;
        let mut authored_camera_count = 0usize;
        let mut disabled_or_hidden_cameras = 0usize;
        let mut active_camera: Option<(i32, EntityUuid, String)> = None;
        let mut proxies = Vec::new();
        let mut has_model_with_cameras_disabled = false;

        for (index, entity) in document.entities.iter().enumerate() {
            let visible = entity_visible_in_document(
                document,
                &by_id,
                &mut visibility_memo,
                &mut visibility_chain,
                index,
            );
            let has_light = has_component(entity, DirectionalLight::COMPONENT_ID)
                || has_component(entity, PointLight::COMPONENT_ID)
                || has_component(entity, SpotLight::COMPONENT_ID);
            if visible && has_light {
                authored_light_count += 1;
            }
            if let Ok(Some(camera)) = entity.typed::<Camera3dSource>() {
                authored_camera_count += 1;
                if visible && camera.enabled {
                    let candidate = (camera.order, entity.id, entity.name.clone());
                    if active_camera
                        .as_ref()
                        .is_none_or(|best| (candidate.0, candidate.1) < (best.0, best.1))
                    {
                        active_camera = Some(candidate);
                    }
                } else {
                    disabled_or_hidden_cameras += 1;
                }
            }
            let has_model = has_component(entity, ModelScene3dSource::COMPONENT_ID);
            if let Ok(Some(model)) = entity.typed::<ModelScene3dSource>()
                && !model.enable_cameras
            {
                has_model_with_cameras_disabled = true;
            }
            let has_mesh = has_component(entity, Mesh3d::COMPONENT_ID);
            let has_collider = has_component(entity, Collider3dSource::COMPONENT_ID);
            if visible && !has_model && !has_mesh && has_collider {
                proxies.push(Preview3dProxyEntry {
                    entity: entity.id,
                    name: entity.name.clone(),
                    reason: "Collider3dSource rendered as a procedural clay proxy mesh".to_owned(),
                });
            }
        }

        let camera = match active_camera {
            Some((order, entity, name)) => Preview3dCameraStatus::AuthoredEntity {
                entity,
                name,
                order,
            },
            None if disabled_or_hidden_cameras > 0 => Preview3dCameraStatus::NoAuthoredCamera {
                reason: "Authored Camera3dSource entities exist, but none are enabled and visible"
                    .to_owned(),
            },
            None if has_model_with_cameras_disabled => Preview3dCameraStatus::NoAuthoredCamera {
                reason: "No authored Camera3dSource (ModelScene3dSource.enable_cameras is false)"
                    .to_owned(),
            },
            None => Preview3dCameraStatus::default(),
        };

        let studio_fill_active = !view_mode.is_game_camera() && authored_light_count == 0;

        Self {
            view_mode,
            quality_tier,
            camera,
            studio_fill_active,
            authored_light_count,
            model_light_count: 0,
            authored_camera_count,
            model_camera_count: 0,
            proxies,
            skipped_components: collect_skipped_components(document),
            missing_products: Vec::new(),
        }
    }

    /// Combines static document classification with live preview ECS observations.
    ///
    /// Always enforces `studio_fill_active == false` in [`Preview3dViewMode::GameCamera`].
    #[must_use]
    pub fn from_document_and_live(
        document: Option<&SceneDocument>,
        view_mode: Preview3dViewMode,
        quality_tier: RenderQualityTier,
        live: Preview3dLiveObservations,
    ) -> Self {
        let skipped_components = document.map_or_else(Vec::new, collect_skipped_components);
        let studio_fill_active = !view_mode.is_game_camera() && live.studio_fill_active;
        Self {
            view_mode,
            quality_tier,
            camera: live.camera.unwrap_or_default(),
            studio_fill_active,
            authored_light_count: live.authored_light_count,
            model_light_count: live.model_light_count,
            authored_camera_count: live.authored_camera_count,
            model_camera_count: live.model_camera_count,
            proxies: live.proxies,
            skipped_components,
            missing_products: live.missing_products,
        }
    }

    #[must_use]
    pub fn has_discrepancies(&self) -> bool {
        !self.proxies.is_empty()
            || !self.skipped_components.is_empty()
            || !self.missing_products.is_empty()
            || (self.view_mode.is_game_camera() && !self.camera.has_camera())
    }

    /// Formats a concise human-readable parity summary suitable for the viewport HUD or status bar.
    #[must_use]
    pub fn summary(&self) -> String {
        let mut parts = vec![
            format!("Tier: {}", self.quality_tier.as_str()),
            self.camera.summary(),
            if self.studio_fill_active {
                format!("Lights: {} (+studio fill)", self.authored_light_count)
            } else if self.authored_light_count == 0 {
                "Lights: 0 (unlit)".to_owned()
            } else if self.model_light_count > 0 {
                format!(
                    "Lights: {} ({} model)",
                    self.authored_light_count, self.model_light_count
                )
            } else {
                format!("Lights: {}", self.authored_light_count)
            },
        ];
        if !self.proxies.is_empty() {
            parts.push(format!("Proxies: {}", self.proxies.len()));
        }
        if !self.skipped_components.is_empty() {
            let names: Vec<&str> = self
                .skipped_components
                .iter()
                .take(3)
                .map(|entry| entry.component_id.as_str())
                .collect();
            let more = self.skipped_components.len().saturating_sub(names.len());
            if more > 0 {
                parts.push(format!("Skipped: {} (+{more})", names.join(", ")));
            } else {
                parts.push(format!("Skipped: {}", names.join(", ")));
            }
        }
        if !self.missing_products.is_empty() {
            parts.push(format!("Missing products: {}", self.missing_products.len()));
        }
        parts.join(" · ")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use nara_asset::AssetProductRef;
    use nara_core::{AssetId, EntityUuid};
    use nara_reflect::{ComponentSchemaVersion, ComponentTypeId, ComponentValue, Schema as _};
    use nara_render_data::{BloomSettings, DdgiVolume3d, GpuParticleEmitter3d, RenderQualityTier};
    use nara_scene::{
        authoring::{SceneComponent, SceneDocument, SceneEntity, SpriteSource},
        components::{
            Camera3dSource, Collider3dSource, DirectionalLight, ParticleEmitter3dSource, PointLight,
        },
        spatial::{Transform3d, Visibility},
    };

    use super::{
        Preview3dCameraStatus, Preview3dLiveObservations, Preview3dMissingProduct,
        Preview3dParityReport, Preview3dProxyEntry, Preview3dSupportLevel, Preview3dViewMode,
        preview_3d_capabilities, preview_3d_capability,
    };

    fn entity_id(suffix: u16) -> EntityUuid {
        format!("90b87da8-b82a-4a5f-90d0-ab6ea378{suffix:04x}")
            .parse()
            .unwrap()
    }

    fn asset_id(suffix: u16) -> AssetId {
        format!("0193a200-1111-7000-8000-00000000{suffix:04x}")
            .parse()
            .unwrap()
    }

    #[test]
    fn manifest_entries_are_unique_with_reasons() {
        let mut seen = BTreeSet::new();
        for entry in preview_3d_capabilities() {
            assert!(
                seen.insert(entry.component_id),
                "duplicate 3D capability entry for {}",
                entry.component_id
            );
            assert!(
                !entry.reason.trim().is_empty(),
                "empty 3D capability reason for {}",
                entry.component_id
            );
        }
        assert_eq!(
            preview_3d_capability(Camera3dSource::COMPONENT_ID).map(|c| c.support),
            Some(Preview3dSupportLevel::Supported)
        );
        assert_eq!(
            preview_3d_capability(Collider3dSource::COMPONENT_ID).map(|c| c.support),
            Some(Preview3dSupportLevel::ProxyOrOverlay)
        );
        for play_only in [
            ParticleEmitter3dSource::COMPONENT_ID,
            GpuParticleEmitter3d::COMPONENT_ID,
            DdgiVolume3d::COMPONENT_ID,
            BloomSettings::COMPONENT_ID,
        ] {
            assert_eq!(
                preview_3d_capability(play_only).map(|c| c.support),
                Some(Preview3dSupportLevel::PlayOnly)
            );
        }
    }

    #[test]
    fn unlit_room_has_studio_fill_only_in_studio_mode_and_never_in_game_camera() {
        let mut doc = SceneDocument::new("4a66a71f-f13a-4d5b-8c0c-b561f7838399".parse().unwrap());
        let mut room = SceneEntity::new(entity_id(1), "Unlit Room");
        room.set(&Transform3d::IDENTITY).unwrap();
        room.set(&Collider3dSource::default()).unwrap();
        doc.entities = vec![room];

        let studio = Preview3dParityReport::inspect_document(
            &doc,
            Preview3dViewMode::Studio,
            RenderQualityTier::High,
        );
        assert!(studio.studio_fill_active);
        assert_eq!(studio.authored_light_count, 0);
        assert_eq!(studio.proxies.len(), 1);
        assert!(!studio.camera.has_camera());

        let game_cam = Preview3dParityReport::inspect_document(
            &doc,
            Preview3dViewMode::GameCamera,
            RenderQualityTier::Medium,
        );
        assert!(!game_cam.studio_fill_active);
        assert_eq!(game_cam.quality_tier, RenderQualityTier::Medium);
        assert!(game_cam.has_discrepancies());
        assert!(game_cam.summary().contains("Lights: 0 (unlit)"));
        assert!(game_cam.summary().contains("No authored camera"));

        // Even if live observations mistakenly claim studio fill is active, GameCamera clamps it false.
        let clamped = Preview3dParityReport::from_document_and_live(
            Some(&doc),
            Preview3dViewMode::GameCamera,
            RenderQualityTier::Low,
            Preview3dLiveObservations {
                studio_fill_active: true,
                proxies: vec![Preview3dProxyEntry {
                    entity: entity_id(1),
                    name: "Unlit Room".to_owned(),
                    reason: "proxy".to_owned(),
                }],
                missing_products: vec![Preview3dMissingProduct {
                    entity: entity_id(1),
                    product: AssetProductRef::primary(asset_id(1)),
                    kind: "model".to_owned(),
                    reason: "missing".to_owned(),
                }],
                ..Default::default()
            },
        );
        assert!(!clamped.studio_fill_active);
        assert_eq!(clamped.missing_products.len(), 1);
    }

    #[test]
    fn report_selects_lowest_order_visible_camera_and_classifies_skipped_components() {
        let mut doc = SceneDocument::new("4a66a71f-f13a-4d5b-8c0c-b561f783839a".parse().unwrap());

        let mut hidden_cam = SceneEntity::new(entity_id(1), "Hidden Cam");
        hidden_cam.set(&Transform3d::IDENTITY).unwrap();
        hidden_cam.set(&Visibility::Hidden).unwrap();
        hidden_cam
            .set(&Camera3dSource {
                order: -10,
                ..Default::default()
            })
            .unwrap();

        let mut primary_cam = SceneEntity::new(entity_id(2), "Main Cam");
        primary_cam.set(&Transform3d::IDENTITY).unwrap();
        primary_cam
            .set(&Camera3dSource {
                order: 1,
                ..Default::default()
            })
            .unwrap();
        primary_cam.set(&BloomSettings::default()).unwrap();

        let mut secondary_cam = SceneEntity::new(entity_id(3), "Secondary Cam");
        secondary_cam.set(&Transform3d::IDENTITY).unwrap();
        secondary_cam
            .set(&Camera3dSource {
                order: 5,
                ..Default::default()
            })
            .unwrap();

        let mut fx = SceneEntity::new(entity_id(4), "Effects");
        fx.set(&Transform3d::IDENTITY).unwrap();
        fx.set(&DirectionalLight::default()).unwrap();
        fx.set(&PointLight::default()).unwrap();
        fx.set(&ParticleEmitter3dSource::default()).unwrap();
        fx.set(&DdgiVolume3d::default()).unwrap();
        fx.set(&SpriteSource::default()).unwrap();
        fx.components.insert(
            ComponentTypeId::new("game.VaultDoorController"),
            SceneComponent::known(ComponentSchemaVersion::ONE, ComponentValue::Bool(true)),
        );

        doc.entities = vec![hidden_cam, primary_cam, secondary_cam, fx];

        let report = Preview3dParityReport::inspect_document(
            &doc,
            Preview3dViewMode::GameCamera,
            RenderQualityTier::Ultra,
        );
        assert_eq!(
            report.camera,
            Preview3dCameraStatus::AuthoredEntity {
                entity: entity_id(2),
                name: "Main Cam".to_owned(),
                order: 1,
            }
        );
        assert_eq!(report.authored_camera_count, 3);
        assert_eq!(report.authored_light_count, 1);
        assert!(!report.studio_fill_active);

        let skipped_ids: Vec<&str> = report
            .skipped_components
            .iter()
            .map(|entry| entry.component_id.as_str())
            .collect();
        assert_eq!(
            skipped_ids,
            vec![
                "game.VaultDoorController",
                BloomSettings::COMPONENT_ID,
                DdgiVolume3d::COMPONENT_ID,
                ParticleEmitter3dSource::COMPONENT_ID,
            ]
        );
        assert!(!skipped_ids.contains(&SpriteSource::COMPONENT_ID));
    }

    #[test]
    fn deep_hierarchy_visibility_memoization_preserves_inheritance_overrides_and_cycles() {
        let mut entities = Vec::with_capacity(2002);
        for depth in 0u16..2000 {
            let mut entity = SceneEntity::new(entity_id(depth + 1), format!("Node{depth}"));
            if depth > 0 {
                entity.parent = Some(entity_id(depth));
            }
            if depth == 0 {
                entity.set(&Visibility::Hidden).unwrap();
            } else if depth == 1000 {
                entity.set(&Visibility::Visible).unwrap();
            } else if depth % 2 == 1 {
                entity.set(&Visibility::Inherited).unwrap();
            }
            if depth == 999 || depth == 1999 {
                entity.set(&Transform3d::IDENTITY).unwrap();
                entity.set(&PointLight::default()).unwrap();
                entity.set(&Collider3dSource::default()).unwrap();
                entity
                    .set(&Camera3dSource {
                        order: if depth == 999 { 0 } else { 2 },
                        ..Default::default()
                    })
                    .unwrap();
            }
            entities.push(entity);
        }

        let mut cycle_a = SceneEntity::new(entity_id(2001), "CycleA");
        cycle_a.parent = Some(entity_id(2002));
        cycle_a.set(&Visibility::Inherited).unwrap();
        let mut cycle_b = SceneEntity::new(entity_id(2002), "CycleB");
        cycle_b.parent = Some(entity_id(2001));
        cycle_b.set(&Transform3d::IDENTITY).unwrap();
        cycle_b.set(&PointLight::default()).unwrap();
        entities.push(cycle_a);
        entities.push(cycle_b);

        let mut forward_doc =
            SceneDocument::new("4a66a71f-f13a-4d5b-8c0c-b561f783839b".parse().unwrap());
        forward_doc.entities = entities.clone();
        let mut reverse_doc = forward_doc.clone();
        reverse_doc.entities.reverse();

        let forward = Preview3dParityReport::inspect_document(
            &forward_doc,
            Preview3dViewMode::GameCamera,
            RenderQualityTier::High,
        );
        let reverse = Preview3dParityReport::inspect_document(
            &reverse_doc,
            Preview3dViewMode::GameCamera,
            RenderQualityTier::High,
        );
        assert_eq!(forward, reverse);
        assert_eq!(forward.authored_camera_count, 2);
        assert_eq!(forward.authored_light_count, 2);
        assert_eq!(
            forward.camera,
            Preview3dCameraStatus::AuthoredEntity {
                entity: entity_id(2000),
                name: "Node1999".to_owned(),
                order: 2,
            }
        );
        assert_eq!(forward.proxies.len(), 1);
        assert_eq!(forward.proxies[0].entity, entity_id(2000));
    }
}
