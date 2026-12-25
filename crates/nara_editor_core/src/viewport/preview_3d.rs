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
    BloomSettings, ColorGradingSettings, FxaaSettings, HdrSettings, RenderLayers,
    RenderQualityTier, ScreenFadeSettings, SharpenSettings, VignetteSettings,
};
use nara_render_data_3d::{
    AmbientCubeGrid3d, AreaLight3d, AtmosphericSky3d, AutoExposure3d, CloudWeatherMap3d,
    DayNightCycle3d, DdgiVolume3d, DepthOfFieldSettings, EnvironmentSettings3d, FogVolume3d,
    FoliageField3dSource, GiDirtyRegion3d, GiEmissiveProxy3d, GpuParticleEmitter3d, GtaoSettings,
    HeroCloudVolume3d, InkCreaseSettings3d, IrradianceProbe3d, LightCookie3d, Lightmap3dSource,
    LightmapAtlas3d, LodGroup3d, LodSettings3d, MaterialInstanceData3d, Mesh3d, MotionBlurSettings,
    MotionVectors3d, MultiMesh3d, NotShadowCaster, NotShadowReceiver, Outline3d, OutlineSettings3d,
    PainterlySettings3d, Pickable3d, PortalLink3d, PortalRoom3d, ProceduralSky,
    ReflectionCapture3d, River3d, SscsSettings, SsilSettings, SsrSettings, StandardMaterial,
    SurfaceAccumulation3d, TaaSettings, TemporalJitter3d, Terrain3dSource, VolumetricClouds3d,
    VolumetricFog3d, VolumetricGodrays3d, Water3d, WaterFloater3d, WorldInteractor3d, WorldUi3d,
};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity},
    components::{
        AmbientLight, AudioListener3d, AudioReverbZone3d, AudioVelocity3d, Billboard3dSource,
        CameraSource, Collider3dSource, Decal3dSource, DirectionalLight, EnvironmentMapSource,
        Fog3dSource, ModelScene3dSource, ParticleEmitter3dSource, PointLight,
        ReflectionProbe3dSource, RigidBody3d, Sensor3d, SkyboxSource, SpatialAudio3d, Spline3d,
        SpotLight, Trail3dSource,
    },
    spatial::{MorphWeights3d, Transform, Visibility, WorldWind3d},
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
    /// An authored `nara.Camera` entity is active (lowest `order`, tie-broken by entity ID).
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
            reason: "No authored PBR camera or enabled model camera in scene".to_owned(),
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
                let label = if name.trim().is_empty() {
                    "CameraSource"
                } else {
                    name
                };
                format!("{label} (order {order})")
            }
            Self::ModelEmbedded { name, .. } if name.trim().is_empty() => "Model camera".to_owned(),
            Self::ModelEmbedded { name, .. } => format!("{name} (model)"),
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
#[derive(Debug, Default, Clone, PartialEq, Eq)]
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

const UNKNOWN_3D_REASON: &str =
    "Not listed in the 3D editor preview capability manifest; evaluated in Play or project runtime";
const CUSTOM_SCRIPT_REASON: &str =
    "Custom or project component is not executed in the static 3D viewport; runs in Play";

macro_rules! preview_3d_table {
    ($($support:ident => [$($id:expr => $reason:expr),* $(,)?]),* $(,)?) => {
        &[$($(Preview3dCapability {
            component_id: $id,
            support: Preview3dSupportLevel::$support,
            reason: $reason,
        },)*)*]
    };
}

const PREVIEW_3D_CAPABILITIES: &[Preview3dCapability] = preview_3d_table! {
    Supported => [
        nara_scene::components::Sprite3dSource::COMPONENT_ID => "Camera-facing 3D sprites with atlas playback and alpha-tested picking",
        nara_scene::components::SpriteAnimatorSource::COMPONENT_ID => "Sprite animation clips sampled for 3D sprites",
        Transform::COMPONENT_ID => "3D local transform propagated into preview world space",
        Visibility::COMPONENT_ID => "Hierarchy visibility propagated into the 3D preview",
        MorphWeights3d::COMPONENT_ID => "Morph weights evaluated on instantiated preview meshes",
        ModelScene3dSource::COMPONENT_ID => "Model scene hierarchy, meshes, materials, skinning, morphs, embedded lights, and cameras previewed live",
        Mesh3d::COMPONENT_ID => "Standalone 3D mesh product rendered directly in the 3D preview",
        StandardMaterial::COMPONENT_ID => "Authored PBR material applied to preview 3D meshes",
        CameraSource::COMPONENT_ID => "Active PBR camera pose, projection, clear color, aspect ratio, and MSAA applied in Game Camera mode",
        DirectionalLight::COMPONENT_ID => "Installed as a live 3D directional light in the preview lighting pass",
        PointLight::COMPONENT_ID => "Installed as a live 3D point light in the preview lighting pass",
        SpotLight::COMPONENT_ID => "Installed as a live 3D spot light in the preview lighting pass",
        AmbientLight::COMPONENT_ID => "Installed as live 3D ambient illumination in the preview lighting pass",
        SkyboxSource::COMPONENT_ID => "Synced as preview skybox / gradient background",
        ProceduralSky::COMPONENT_ID => "Synced as preview procedural sky gradient",
        NotShadowCaster::COMPONENT_ID => "Shadow-caster exclusion synced onto preview meshes",
        NotShadowReceiver::COMPONENT_ID => "Shadow-receiver exclusion synced onto preview meshes",
        RenderLayers::COMPONENT_ID => "Render-layer mask synced onto preview meshes and Game Camera view",
        Outline3d::COMPONENT_ID => "Selection outline mask supported by the 3D pass",
        OutlineSettings3d::COMPONENT_ID => "Selection outline settings managed by the 3D viewport",
        GtaoSettings::COMPONENT_ID => "GTAO ambient occlusion supported in the 3D pass",
    ],
    ProxyOrOverlay => [
        Collider3dSource::COMPONENT_ID => "Shown as a 3D collider wireframe or clay proxy; physics simulation runs in Play",
    ],
    PlayOnly => [
        ParticleEmitter3dSource::COMPONENT_ID => "CPU 3D particle simulation is paused in the static 3D viewport; runs in Play",
        GpuParticleEmitter3d::COMPONENT_ID => "GPU 3D particle simulation is not registered in the static 3D viewport; runs in Play",
        Trail3dSource::COMPONENT_ID => "3D motion trails require continuous runtime motion; runs in Play",
        Billboard3dSource::COMPONENT_ID => "3D billboard hydration runs in the full runtime / Play host",
        Decal3dSource::COMPONENT_ID => "3D decal projection runs in the full runtime / Play host",
        Fog3dSource::COMPONENT_ID => "Camera fog hydration runs in the full runtime / Play host",
        EnvironmentMapSource::COMPONENT_ID => "Environment IBL map hydration runs in the full runtime / Play host",
        EnvironmentSettings3d::COMPONENT_ID => "Environment IBL settings run in the full runtime / Play host",
        ReflectionProbe3dSource::COMPONENT_ID => "Reflection probe sampling runs in the full runtime / Play host",
        ReflectionCapture3d::COMPONENT_ID => "Reflection capture passes run in the full runtime / Play host",
        AreaLight3d::COMPONENT_ID => "Area light hydration runs in the full runtime / Play host",
        LightCookie3d::COMPONENT_ID => "Light cookie atlases run in the full runtime / Play host",
        Lightmap3dSource::COMPONENT_ID => "Baked lightmap binding runs in the full runtime / Play host",
        LightmapAtlas3d::COMPONENT_ID => "Baked lightmap atlas streaming runs in the full runtime / Play host",
        IrradianceProbe3d::COMPONENT_ID => "Irradiance probe sampling runs in the full runtime / Play host",
        SsilSettings::COMPONENT_ID => "Screen-space indirect lighting (GI) pass is not registered in the static 3D viewport; runs in Play",
        SscsSettings::COMPONENT_ID => "Screen-space contact shadows pass runs in the full runtime / Play host",
        DdgiVolume3d::COMPONENT_ID => "DDGI global illumination volume pass is not registered in the static 3D viewport; runs in Play",
        GiDirtyRegion3d::COMPONENT_ID => "GI dirty-region invalidation runs with DDGI in Play",
        GiEmissiveProxy3d::COMPONENT_ID => "GI emissive proxies run with DDGI in Play",
        AmbientCubeGrid3d::COMPONENT_ID => "Ambient cube grid GI runs in the full runtime / Play host",
        HdrSettings::COMPONENT_ID => "Camera HDR tone-mapping post-process runs in the full runtime / Play host",
        BloomSettings::COMPONENT_ID => "Bloom post-process pass runs in the full runtime / Play host",
        TaaSettings::COMPONENT_ID => "Temporal anti-aliasing post-process pass runs in the full runtime / Play host",
        SsrSettings::COMPONENT_ID => "Screen-space reflections post-process pass runs in the full runtime / Play host",
        DepthOfFieldSettings::COMPONENT_ID => "Depth-of-field post-process pass runs in the full runtime / Play host",
        MotionBlurSettings::COMPONENT_ID => "Motion-blur post-process pass runs in the full runtime / Play host",
        MotionVectors3d::COMPONENT_ID => "Motion-vector velocity rendering runs with temporal post-process in Play",
        TemporalJitter3d::COMPONENT_ID => "Temporal jitter runs with TAA in Play",
        FxaaSettings::COMPONENT_ID => "FXAA post-process pass runs in the full runtime / Play host",
        ColorGradingSettings::COMPONENT_ID => "Color-grading LUT post-process pass runs in the full runtime / Play host",
        SharpenSettings::COMPONENT_ID => "Sharpen post-process pass runs in the full runtime / Play host",
        VignetteSettings::COMPONENT_ID => "Vignette post-process pass runs in the full runtime / Play host",
        ScreenFadeSettings::COMPONENT_ID => "Screen-fade post-process pass runs in the full runtime / Play host",
        PainterlySettings3d::COMPONENT_ID => "Painterly stylized post-process pass runs in the full runtime / Play host",
        InkCreaseSettings3d::COMPONENT_ID => "Ink-crease stylized post-process pass runs in the full runtime / Play host",
        AutoExposure3d::COMPONENT_ID => "Auto-exposure adaptation runs continuously in Play",
        VolumetricFog3d::COMPONENT_ID => "Volumetric fog pass runs in the full runtime / Play host",
        FogVolume3d::COMPONENT_ID => "Local volumetric fog volumes run in the full runtime / Play host",
        AtmosphericSky3d::COMPONENT_ID => "Atmospheric scattering sky pass runs in the full runtime / Play host",
        DayNightCycle3d::COMPONENT_ID => "Day-night cycle progression runs in Play",
        VolumetricClouds3d::COMPONENT_ID => "Volumetric clouds pass runs in the full runtime / Play host",
        CloudWeatherMap3d::COMPONENT_ID => "Cloud weather map runs with volumetric clouds in Play",
        HeroCloudVolume3d::COMPONENT_ID => "Hero cloud volumes run with volumetric clouds in Play",
        VolumetricGodrays3d::COMPONENT_ID => "Volumetric godrays pass runs in the full runtime / Play host",
        Water3d::COMPONENT_ID => "Water surface simulation and shading run in the full runtime / Play host",
        River3d::COMPONENT_ID => "River hydrology mesh rendering runs in the full runtime / Play host",
        WaterFloater3d::COMPONENT_ID => "Water buoyancy simulation runs in Play",
        WorldInteractor3d::COMPONENT_ID => "World surface interactors run in Play",
        Terrain3dSource::COMPONENT_ID => "Terrain streaming and clipmap rendering run in the full runtime / Play host",
        FoliageField3dSource::COMPONENT_ID => "Procedural foliage instancing runs in the full runtime / Play host",
        SurfaceAccumulation3d::COMPONENT_ID => "Weather surface accumulation runs in Play",
        MultiMesh3d::COMPONENT_ID => "MultiMesh3d instancing is driven by runtime game code; runs in Play",
        LodGroup3d::COMPONENT_ID => "Manual LOD group switching runs in the full runtime / Play host",
        LodSettings3d::COMPONENT_ID => "Per-camera LOD bias settings run in the full runtime / Play host",
        MaterialInstanceData3d::COMPONENT_ID => "Per-instance custom shader parameters run in Play",
        WorldUi3d::COMPONENT_ID => "World-space 3D UI canvases render in the full runtime / Play host",
        PortalRoom3d::COMPONENT_ID => "Portal room visibility culling runs in Play",
        PortalLink3d::COMPONENT_ID => "Portal link visibility culling runs in Play",
        Pickable3d::COMPONENT_ID => "Runtime 3D picking policy applies in Play; editor uses viewport selection",
        Spline3d::COMPONENT_ID => "3D spline path evaluation is driven by runtime consumers in Play",
        WorldWind3d::COMPONENT_ID => "World wind force fields run in Play",
        RigidBody3d::COMPONENT_ID => "3D rigid-body physics simulation runs in Play",
        Sensor3d::COMPONENT_ID => "3D physics sensor overlap queries run in Play",
        AudioListener3d::COMPONENT_ID => "3D spatial audio listening runs in Play",
        SpatialAudio3d::COMPONENT_ID => "3D spatial audio playback runs in Play",
        AudioReverbZone3d::COMPONENT_ID => "3D audio reverb zones run in Play",
        AudioVelocity3d::COMPONENT_ID => "3D Doppler velocity tracking runs in Play",
        "nara.CameraFollow" => "Camera follow runs in Play",
        "nara.CameraFraming" => "Group framing runs in Play",
        "nara.CameraConfiner" => "Camera confinement runs in Play",
        "nara.CameraShake" => "Camera shake runs in Play",
        "nara.VirtualCamera" => "Virtual camera blending runs in Play",
        "nara.CameraBrain" => "Camera switching runs in Play",
        "nara.CameraLens" => "Lens control runs in Play",
        "nara.TelephotoRig" => "Telephoto framing runs in Play",
        "nara.AtmosphereVolume" => "Atmosphere weighting runs in Play",
        "nara.AtmosphereSettings" => "Atmosphere blending runs in Play",
        "nara.Velocity3d" => "3D rigid-body velocity integration runs in Play",
        "nara.PhysicsMaterial" => "Contact friction and restitution run in Play",
        "nara.Damping3d" => "3D linear and angular damping run in Play",
        "nara.GravityScale3d" => "3D gravity scaling runs in Play",
        "nara.LockedAxes3d" => "3D physics axis locks run in Play",
        "nara.MassProperties3d" => "3D physics mass properties run in Play",
        "nara.Dominance3d" => "3D physics dominance groups run in Play",
        "nara.Ccd3d" => "3D continuous collision detection runs in Play",
        "nara.CharacterController3d" => "3D character controller kinematics run in Play",
        "nara.NavAgent3d" => "3D navigation pathfinding and steering run in Play",
        "nara.NavObstacle3d" => "3D dynamic navigation obstacles run in Play",
    ],
};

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

const NEUTRAL_OR_2D_BUILTINS: &[&str] = &[
    "SpriteSource",
    "TilemapSource",
    "TileOrientations",
    "ColliderSource",
    "ColliderGeometrySource",
    "AnimationSource",
    "Tags",
    "PrefabOrigin",
    "PrefabMember",
    "PrefabRootBindings",
    "DespawnAfter",
    "SpatialDiscontinuity",
];

fn is_unknown_3d_builtin(component_id: &str) -> bool {
    let Some(name) = component_id.strip_prefix("nara.") else {
        return false;
    };
    let stem = name.strip_suffix("Source").unwrap_or(name);
    !stem.ends_with("2d") && !NEUTRAL_OR_2D_BUILTINS.contains(&name) && stem.ends_with("3d")
}

fn collect_skipped_components(document: &SceneDocument) -> Vec<Preview3dSkippedEntry> {
    let mut skipped: BTreeMap<String, (Preview3dSupportLevel, String, Vec<EntityUuid>)> =
        BTreeMap::new();
    for entity in &document.entities {
        for component_id in entity.components.keys() {
            let id = component_id.as_str();
            let reason = match preview_3d_capability(id) {
                Some(cap) if cap.support == Preview3dSupportLevel::PlayOnly => Some(cap.reason),
                Some(_) => None,
                None if is_unknown_3d_builtin(id) => Some(UNKNOWN_3D_REASON),
                None if !id.starts_with("nara.") => Some(CUSTOM_SCRIPT_REASON),
                None => None,
            };
            if let Some(reason) = reason {
                skipped
                    .entry(id.to_owned())
                    .or_insert_with(|| {
                        (
                            Preview3dSupportLevel::PlayOnly,
                            reason.to_owned(),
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

pub(super) fn entities_with_visibility(
    document: &SceneDocument,
) -> impl Iterator<Item = (&SceneEntity, bool)> {
    let by_id: HashMap<EntityUuid, usize> = document
        .entities
        .iter()
        .enumerate()
        .map(|(index, entity)| (entity.id, index))
        .collect();
    let mut visibility_memo = vec![VisibilityMemo::Unvisited; document.entities.len()];
    let mut visibility_chain = Vec::new();

    document
        .entities
        .iter()
        .enumerate()
        .map(move |(index, entity)| {
            let visible = entity_visible_in_document(
                document,
                &by_id,
                &mut visibility_memo,
                &mut visibility_chain,
                index,
            );
            (entity, visible)
        })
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
        let mut authored_light_count = 0usize;
        let mut authored_camera_count = 0usize;
        let mut disabled_or_hidden_cameras = 0usize;
        let mut active_camera: Option<(i32, EntityUuid, String)> = None;
        let mut proxies = Vec::new();
        let mut has_model_with_cameras_disabled = false;

        for (entity, visible) in entities_with_visibility(document) {
            let has = |id| has_component(entity, id);
            if visible
                && [
                    DirectionalLight::COMPONENT_ID,
                    PointLight::COMPONENT_ID,
                    SpotLight::COMPONENT_ID,
                ]
                .into_iter()
                .any(has)
            {
                authored_light_count += 1;
            }
            if let Ok(Some(camera)) = entity.typed::<CameraSource>()
                && camera.pipeline == nara_scene::components::CameraKind::Pbr3d
            {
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
            if let Ok(Some(model)) = entity.typed::<ModelScene3dSource>()
                && !model.enable_cameras
            {
                has_model_with_cameras_disabled = true;
            }
            if visible
                && !has(ModelScene3dSource::COMPONENT_ID)
                && !has(Mesh3d::COMPONENT_ID)
                && has(Collider3dSource::COMPONENT_ID)
            {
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
                reason: "Authored PBR cameras exist, but none are enabled and visible".to_owned(),
            },
            None if has_model_with_cameras_disabled => Preview3dCameraStatus::NoAuthoredCamera {
                reason: "No authored PBR camera (ModelScene3dSource.enable_cameras is false)"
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
    use nara_render_data::{BloomSettings, RenderQualityTier};
    use nara_render_data_3d::{DdgiVolume3d, GpuParticleEmitter3d};
    use nara_scene::{
        authoring::{SceneComponent, SceneDocument, SceneEntity, SpriteSource},
        components::{
            CameraSource, Collider3dSource, DirectionalLight, ParticleEmitter3dSource, PointLight,
        },
        spatial::{Transform, Visibility},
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
            preview_3d_capability(CameraSource::COMPONENT_ID).map(|c| c.support),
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
        room.set(&Transform::IDENTITY).unwrap();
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
        hidden_cam.set(&Transform::IDENTITY).unwrap();
        hidden_cam.set(&Visibility::Hidden).unwrap();
        hidden_cam
            .set(&CameraSource {
                order: -10,
                ..CameraSource::pbr_3d()
            })
            .unwrap();

        let mut primary_cam = SceneEntity::new(entity_id(2), "Main Cam");
        primary_cam.set(&Transform::IDENTITY).unwrap();
        primary_cam
            .set(&CameraSource {
                order: 1,
                ..CameraSource::pbr_3d()
            })
            .unwrap();
        primary_cam.set(&BloomSettings::default()).unwrap();

        let mut secondary_cam = SceneEntity::new(entity_id(3), "Secondary Cam");
        secondary_cam.set(&Transform::IDENTITY).unwrap();
        secondary_cam
            .set(&CameraSource {
                order: 5,
                ..CameraSource::pbr_3d()
            })
            .unwrap();

        let mut fx = SceneEntity::new(entity_id(4), "Effects");
        fx.set(&Transform::IDENTITY).unwrap();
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
                entity.set(&Transform::IDENTITY).unwrap();
                entity.set(&PointLight::default()).unwrap();
                entity.set(&Collider3dSource::default()).unwrap();
                entity
                    .set(&CameraSource {
                        order: if depth == 999 { 0 } else { 2 },
                        ..CameraSource::pbr_3d()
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
        cycle_b.set(&Transform::IDENTITY).unwrap();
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
