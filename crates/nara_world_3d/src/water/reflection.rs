use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};

use nara_app::{App, CoreStage, PluginError};
use nara_asset::Handle;
use nara_core::{Color, Mat4, Vec3, Vec4, ViewMapping3d, ViewportRect};
use nara_ecs::{
    CachedQuery, Component, Entity, IntoScheduleConfigs, Query, QueryState, Res, ResMut, Resource,
    World,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
};
use nara_render_3d::{
    AtmosphericSky3d, AutoExposure3d, Camera, CameraCut3d, CameraEntityExclusions3d,
    CameraLightingCut3d, EnvironmentMap, EnvironmentSettings3d, Fog3d, ProceduralSky, Skybox,
};
use nara_render_core::RenderFramePacketExt;
use nara_render_core::{
    Extent2d, ExtractedView, ImageTargetState, PostProcessMode, RenderFramePacket,
    RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket, RenderImageTargets,
    RenderTarget, RenderTargetDependency, RenderViewId, ViewDimension,
    gpu::{GpuContext, GpuWorkStatus, WgpuImageOutput, WgpuRenderError},
    view::{AdditionalViews, RenderExtractSet},
};
use nara_render_data::RenderLayers;
use nara_render_data_3d::TemporalJitter3d;
use nara_scene::{
    WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    components::EnvironmentMapSource,
    spatial::{GlobalTransform, InheritedVisibility, OriginRebaseHandlerSet, SpatialSet},
};
use thiserror::Error;

use super::{EnvironmentSnapshot3d, Surface, SurfaceFrustum, Water3d, water_visible};

/// Runtime binding to a mirrored camera's image target.
#[derive(Clone, Copy, Debug, Component)]
#[require(Water3d)]
pub struct WaterPlanarReflection(pub Handle<RenderImage2d>);

/// Attach to a managed rig when another consumer needs its image even without visible water.
#[derive(Clone, Copy, Debug, Default, Component)]
pub struct AlwaysRenderPlanarReflection;

/// Controls how often a managed [`WaterPlanarReflectionRig3d`] re-renders its
/// mirrored HDR reflection producer view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlanarReflectionRefreshPolicy {
    /// Render the planar reflection producer every frame (default).
    #[default]
    EveryFrame,
    /// Re-render the planar reflection producer every `interval` frames (`>= 1`) and
    /// reuse the last published HDR reflection image on skipped frames.
    /// Automatically forces an immediate refresh on resize, reflection plane change,
    /// camera cut / large camera jump, target/device reset, or missing history.
    EveryNFrames(u32),
}

impl PlanarReflectionRefreshPolicy {
    /// Returns the effective refresh cadence in frames (`>= 1`).
    /// `EveryFrame`, `EveryNFrames(0)`, and `EveryNFrames(1)` all return `1`.
    #[must_use]
    pub const fn effective_interval(self) -> u32 {
        match self {
            Self::EveryFrame => 1,
            Self::EveryNFrames(interval) => {
                if interval <= 1 {
                    1
                } else {
                    interval
                }
            }
        }
    }
}

/// Marks an auxiliary camera at reflection depth one.
#[derive(Clone, Copy, Debug, Default, Component)]
pub struct PlanarReflectionGuard;

#[derive(Debug, Component)]
#[component(clone_behavior = Ignore)]
struct OwnedPlanarReflectionCamera {
    image: Handle<RenderImage2d>,
    view_id: RenderViewId,
    managed: bool,
}

impl OwnedPlanarReflectionCamera {
    fn matches(&self, image: Handle<RenderImage2d>, view_id: RenderViewId) -> bool {
        self.image == image && self.view_id == view_id
    }
}

type RigKey = (Handle<RenderImage2d>, RenderViewId, Entity);
// Standalone rigs support literal construction. Only the spawned rig bundle
// owns its policy. A bare descriptor can look it up without extending its life.
static POLICIES: LazyLock<Mutex<HashMap<RigKey, Weak<RigPolicy>>>> = LazyLock::new(Mutex::default);

#[derive(Debug)]
struct RigPolicy {
    key: RigKey,
    refresh: Mutex<PlanarReflectionRefreshPolicy>,
}
impl Drop for RigPolicy {
    fn drop(&mut self) {
        let mut policies = POLICIES.lock().unwrap_or_else(PoisonError::into_inner);
        if policies
            .get(&self.key)
            .is_some_and(|entry| std::ptr::eq(entry.as_ptr(), self))
        {
            policies.remove(&self.key);
        }
    }
}

#[derive(Clone, Debug, Component)]
struct RigOwner(Arc<RigPolicy>);

/// Spawn the complete bundle so the policy follows the rig across ECS moves.
#[derive(Clone, Debug, nara_ecs::Bundle)]
pub struct WaterPlanarReflectionBundle {
    rig: WaterPlanarReflectionRig3d,
    owner: RigOwner,
}
impl std::ops::Deref for WaterPlanarReflectionBundle {
    type Target = WaterPlanarReflectionRig3d;
    fn deref(&self) -> &Self::Target {
        &self.rig
    }
}
impl std::ops::DerefMut for WaterPlanarReflectionBundle {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.rig
    }
}
impl WaterPlanarReflectionBundle {
    /// Release this lease and move just the camera descriptor into an existing rig slot.
    /// Insert the whole bundle when transferring a custom refresh policy.
    #[must_use]
    pub fn into_descriptor(self) -> WaterPlanarReflectionRig3d {
        self.rig
    }

    #[must_use]
    pub fn with_refresh_policy(mut self, policy: PlanarReflectionRefreshPolicy) -> Self {
        self.set_refresh_policy(policy);
        self
    }
    pub fn set_refresh_policy(&mut self, policy: PlanarReflectionRefreshPolicy) {
        *self
            .owner
            .0
            .refresh
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = policy;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Component)]
#[component(clone_behavior = Ignore)]
struct ReflectionConsumer {
    camera: Entity,
    view: RenderViewId,
    target: RenderTarget,
}

/// A persistent camera and image target for one planar reflection.
///
/// Spawn this component in an [`App`] with [`crate::World3dRenderPlugin`] for automatic
/// single-submission HDR reflection extraction, or call [`Self::prepare_reflection_view`]
/// directly when assembling a custom [`nara_render_core::RenderFrameBuilder`] batch.
#[derive(Clone, Debug, Component)]
// Discard observes the outgoing value even if Mut<T> replaced it since the last extraction.
#[component(clone_behavior = Ignore, on_insert = manage_reflection_camera, on_discard = manage_reflection_camera)]
pub struct WaterPlanarReflectionRig3d {
    pub plane_origin: Vec3,
    /// Unit length is recovered when planning. The normal points to the retained half-space.
    pub plane_normal: Vec3,
    /// Additional layers to omit from the reflection.
    pub reflection_layer_exclude: RenderLayers,
    pub target: RenderImagePacket,
    pub camera_entity: Entity,
    pub view_id: RenderViewId,
}

#[derive(Clone, Copy, Debug)]
pub struct PlanarReflectionView3d {
    pub view: ExtractedView,
    pub target: RenderImagePacket,
    pub dependency: RenderTargetDependency,
    pub layers: RenderLayers,
    pub world_from_camera: Mat4,
    pub projection: Mat4,
    pub exposure_ev: f32,
}

/// Producer components to manage explicitly instead of inheriting them from the main camera.
/// An opted-out component can also be omitted to suppress that input on the producer.
#[derive(Clone, Copy, Debug, Default, Component)]
pub struct PlanarReflectionEnvironmentOverrides {
    pub atmospheric_sky: bool,
    /// Manage the producer's [`Skybox`] and [`ProceduralSky`] together.
    pub skybox: bool,
    /// Manage the producer's [`EnvironmentMap`] and [`EnvironmentMapSource`] together.
    pub environment_map: bool,
    pub environment_settings: bool,
    pub fog: bool,
}

#[derive(Debug, Error)]
pub enum PlanarReflectionError {
    #[error("planar reflection cameras cannot produce another planar reflection")]
    Recursion,
    #[error("planar reflection requires a dedicated camera and image target")]
    Feedback,
    #[error("the persistent planar reflection camera is missing")]
    MissingCamera,
    #[error("planar reflection requires a 3D view with separate camera and projection matrices")]
    InvalidView,
    #[error("the water plane or its intersection with the reflected frustum is degenerate")]
    InvalidPlane,
    #[error("failed to allocate planar reflection image or view identity")]
    TargetAllocation,
}

/// Mirrors a captured camera and clips the reflection to the water plane in reverse-Z.
/// The center ray must cross the plane in front of the reflected eye. An oblique far
/// plane can shorten the reflection frustum near its edges.
pub fn plan_planar_reflection_view(
    world: &World,
    main: &ExtractedView,
    rig: &WaterPlanarReflectionRig3d,
) -> Result<PlanarReflectionView3d, PlanarReflectionError> {
    if world
        .get::<PlanarReflectionGuard>(main.camera_entity)
        .is_some()
    {
        return Err(PlanarReflectionError::Recursion);
    }
    let target = RenderTarget::Image(rig.target.image());
    if main.camera_entity == rig.camera_entity || main.target == target || main.id == rig.view_id {
        return Err(PlanarReflectionError::Feedback);
    }
    let mapping = main
        .mapping_3d()
        .ok_or(PlanarReflectionError::InvalidView)?;
    let eye = mapping
        .camera_world_position()
        .ok_or(PlanarReflectionError::InvalidView)?;
    let basis = mapping
        .world_to_view_normal_matrix()
        .ok_or(PlanarReflectionError::InvalidView)?
        .transpose();
    let main_projection = mapping
        .view_to_clip_matrix()
        .ok_or(PlanarReflectionError::InvalidView)?;
    let normal = rig
        .plane_normal
        .as_dvec3()
        .try_normalize()
        .ok_or(PlanarReflectionError::InvalidPlane)?;
    let height = (eye.as_dvec3() - rig.plane_origin.as_dvec3()).dot(normal);
    if !height.is_finite() || height <= 1e-5 {
        return Err(PlanarReflectionError::InvalidPlane);
    }
    let reflect = |axis: Vec3| {
        let axis = axis.as_dvec3();
        (axis - 2.0 * axis.dot(normal) * normal)
            .as_vec3()
            .extend(0.0)
    };
    // Flipping local X restores the camera's handedness and preserves mesh winding.
    // WaterPlanarReflection samples this producer with the inverse X flip.
    let world_from_camera = Mat4::from_cols(
        reflect(-basis.x_axis),
        reflect(basis.y_axis),
        reflect(basis.z_axis),
        (eye.as_dvec3() - 2.0 * height * normal)
            .as_vec3()
            .extend(1.0),
    );
    let x_flip = Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
    let projection = x_flip * main_projection * x_flip;
    let normal = normal.as_vec3().extend(0.0);
    let plane = (world_from_camera.transpose() * normal)
        .truncate()
        .extend(-height as f32);
    // A far corner can cross the plane even if the original orthographic center ray
    // points away from it. Validate the ray before replacing the depth row.
    if projection.row(3).truncate() == Vec3::ZERO {
        let inverse = projection.inverse();
        let near = inverse.project_point3(Vec3::Z);
        let far = inverse.project_point3(Vec3::ZERO);
        let direction = (far - near).normalize_or_zero();
        let denominator = plane.truncate().dot(direction);
        let distance = -plane.dot(near.extend(1.0)) / denominator;
        let hit = near.dot(direction) + distance;
        if !(denominator > 1e-6
            && hit.is_finite()
            && hit > 1e-5
            && distance >= 0.0
            && distance < (far - near).length())
        {
            return Err(PlanarReflectionError::InvalidPlane);
        }
    }
    let clip_plane = projection.inverse().transpose() * plane;
    let intersection = clip_plane.dot(Vec4::new(
        clip_plane.x.signum(),
        clip_plane.y.signum(),
        0.0,
        1.0,
    ));
    if !intersection.is_finite() || intersection <= 1e-6 {
        return Err(PlanarReflectionError::InvalidPlane);
    }
    // Reverse-Z's near inequality is w - z >= 0. Scale it so the opposite
    // far corner (z = 0) stays on the modified far plane, even at infinity.
    let clipped = |scale: f32| {
        let row = projection.row(3) - plane / scale;
        let mut projection = projection;
        projection.x_axis.z = row.x;
        projection.y_axis.z = row.y;
        projection.z_axis.z = row.z;
        projection.w_axis.z = row.w;
        let mapping = ViewMapping3d::from_camera(world_from_camera, projection)?;
        mapping.ray(nara_core::Vec2::ZERO)?;
        Some((projection, mapping))
    };
    // The stock camera requires a forward center-ray interval. For grazing frusta the
    // opposite corner can send that ray's far endpoint behind the eye. In that case
    // anchor the oblique far plane at the original far center (just inside when infinite).
    let (projection, mapping) = clipped(intersection)
        .or_else(|| {
            if clip_plane.w > 1e-6 {
                clipped(0.9999 * clip_plane.w)
            } else {
                None
            }
        })
        .ok_or(PlanarReflectionError::InvalidPlane)?;
    let viewport =
        ViewportRect::from_extent(rig.target.extent()).ok_or(PlanarReflectionError::InvalidView)?;
    let layers = RenderLayers::from_mask(main.view_layers);
    let layers = RenderLayers::from_bits(layers.bits() & !rig.reflection_layer_exclude.bits());
    let exposure_ev = world
        .get::<Camera>(main.camera_entity)
        .and_then(Camera::pbr)
        .map_or(0.0, |camera| camera.exposure);
    Ok(PlanarReflectionView3d {
        view: ExtractedView::from_camera(
            rig.view_id,
            rig.camera_entity,
            layers.mask(),
            target,
            viewport,
            mapping,
            0,
            Some(Color::TRANSPARENT),
        ),
        target: rig
            .target
            .with_hdr()
            .with_post_process_mode(PostProcessMode::Disabled),
        dependency: RenderTargetDependency {
            producer: rig.target.image(),
            consumer: main.target,
        },
        layers,
        world_from_camera,
        projection,
        exposure_ev: if exposure_ev.is_finite() {
            exposure_ev.clamp(-32.0, 32.0)
        } else {
            0.0
        },
    })
}

impl WaterPlanarReflectionRig3d {
    /// Allocates a persistent HDR reflection target, auxiliary camera entity, and view ID.
    /// Inserting the rig as an ECS component transfers camera cleanup to the render plugin.
    /// Keep a manual rig alive while using its camera. The next extraction retires a producer
    /// abandoned by its last handle. Keep the allocated image, camera and view ID together.
    pub fn create(
        world: &mut World,
        plane_origin: Vec3,
        plane_normal: Vec3,
        extent: Extent2d,
    ) -> Result<WaterPlanarReflectionBundle, PlanarReflectionError> {
        let image = RenderImage2d::allocate_handle()
            .map_err(|_| PlanarReflectionError::TargetAllocation)?;
        let target = RenderImagePacket::new(image, extent)
            .map_err(|_| PlanarReflectionError::TargetAllocation)?
            .with_hdr()
            .with_post_process_mode(PostProcessMode::Disabled);
        let view_id = RenderViewId::try_acquire().ok_or(PlanarReflectionError::TargetAllocation)?;
        let camera_entity = world
            .spawn((
                Camera {
                    enabled: false,
                    ..Camera::pbr_3d()
                },
                nara_render_3d::CameraShadows3d::Reduced {
                    max_cascade_resolution: 512,
                    local_shadows: false,
                },
                PlanarReflectionGuard,
                nara_render_data::InternalViewProducer,
                OwnedPlanarReflectionCamera {
                    image,
                    view_id,
                    managed: false,
                },
            ))
            .id();
        let bundle = Self {
            plane_origin,
            plane_normal,
            reflection_layer_exclude: RenderLayers::NONE,
            target,
            camera_entity,
            view_id,
        }
        .with_refresh_policy(PlanarReflectionRefreshPolicy::EveryFrame);
        Ok(bundle)
    }

    fn key(&self) -> RigKey {
        (self.target.image(), self.view_id, self.camera_entity)
    }

    /// Attach an owned cadence to a caller-supplied camera descriptor.
    #[must_use]
    pub fn with_refresh_policy(
        self,
        policy: PlanarReflectionRefreshPolicy,
    ) -> WaterPlanarReflectionBundle {
        let key = self.key();
        let mut policies = POLICIES.lock().unwrap_or_else(PoisonError::into_inner);
        let owner = policies
            .get(&key)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let owner = Arc::new(RigPolicy {
                    key,
                    refresh: Mutex::new(policy),
                });
                policies.insert(key, Arc::downgrade(&owner));
                owner
            });
        drop(policies);
        let mut bundle = WaterPlanarReflectionBundle {
            rig: self,
            owner: RigOwner(owner),
        };
        bundle.set_refresh_policy(policy);
        bundle
    }

    /// Returns the configured planar reflection refresh policy.
    #[must_use]
    pub fn refresh_policy(&self) -> PlanarReflectionRefreshPolicy {
        let owner = POLICIES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&self.key())
            .and_then(Weak::upgrade);
        owner.map_or_else(Default::default, |owner| {
            *owner.refresh.lock().unwrap_or_else(PoisonError::into_inner)
        })
    }

    /// Configures a receiver. Insert the returned binding on the water entity to exclude it
    /// from the producer view.
    pub fn bind_water(&mut self, water: &mut Water3d) -> WaterPlanarReflection {
        water.planar_reflection_flip_x = true;
        WaterPlanarReflection(self.target.image())
    }

    /// Configures the producer camera and records the exposure for the specified frame.
    /// Add the returned view, image target, and dependency to the same batch as `main`.
    /// On failure, omit all three from the batch so water falls back to its environment.
    pub fn prepare_reflection_view(
        &self,
        world: &mut World,
        main: &ExtractedView,
        generation: RenderFrameSourceGeneration,
        frame_index: u64,
    ) -> Result<PlanarReflectionView3d, PlanarReflectionError> {
        let plan = self.configure_producer_camera(world, main)?;
        world.resource_mut::<WaterPlanarReflections>().0.insert(
            plan.target.image(),
            PlanarReflection::Frame {
                consumer: main.id,
                generation,
                frame_index,
                exposure: plan.exposure_ev.exp2(),
            },
        );
        Ok(plan)
    }

    fn prepare_extracted_reflection_view(
        &self,
        world: &mut World,
        main: &ExtractedView,
        plan: PlanarReflectionView3d,
        exclusions: &[Entity],
        cache_history: bool,
    ) -> Result<PlanarReflectionView3d, PlanarReflectionError> {
        world
            .get_resource_or_init::<WaterPlanarReflections>()
            .remove(self.target.image());
        let plan = self.configure_producer_camera_with(world, main, plan, Some(exclusions))?;
        world.resource_mut::<WaterPlanarReflections>().0.insert(
            plan.target.image(),
            PlanarReflection::Extracted {
                consumer: main.id,
                exposure: plan.exposure_ev.exp2(),
                cache_history,
            },
        );
        Ok(plan)
    }

    fn configure_producer_camera(
        &self,
        world: &mut World,
        main: &ExtractedView,
    ) -> Result<PlanarReflectionView3d, PlanarReflectionError> {
        world
            .get_resource_or_init::<WaterPlanarReflections>()
            .remove(self.target.image());
        let plan = plan_planar_reflection_view(world, main, self)?;
        let plan = self.configure_producer_camera_with(world, main, plan, None)?;
        // Standalone packets bypass PublishViews. Only this manual path needs a component copy.
        let explicit = world
            .get::<PlanarReflectionEnvironmentOverrides>(self.camera_entity)
            .is_some_and(|overrides| overrides.fog);
        EnvironmentInheritance {
            world,
            main: main.camera_entity,
            producer: self.camera_entity,
        }
        .component::<Fog3d>(explicit);
        Ok(plan)
    }

    fn configure_producer_camera_with(
        &self,
        world: &mut World,
        main: &ExtractedView,
        plan: PlanarReflectionView3d,
        excluded: Option<&[Entity]>,
    ) -> Result<PlanarReflectionView3d, PlanarReflectionError> {
        let main_camera = world
            .get::<Camera>(main.camera_entity)
            .filter(|c| c.pbr().is_some())
            .copied()
            .unwrap_or_else(Camera::pbr_3d);
        let config = main_camera.pbr().copied().unwrap_or_default();
        let geometry_cut = config
            .history_cut
            .into_iter()
            .chain(world.get::<CameraCut3d>(main.camera_entity).copied())
            .max_by_key(|cut| cut.revision());
        let lighting_cut = world
            .get::<CameraLightingCut3d>(main.camera_entity)
            .copied();
        let consumer = ReflectionConsumer {
            camera: main.camera_entity,
            view: main.id,
            target: main.target,
        };
        let mut exclusions = world
            .get::<CameraEntityExclusions3d>(main.camera_entity)
            .cloned()
            .unwrap_or_default();
        if let Some(excluded) = excluded {
            exclusions.0.extend(excluded.iter().copied());
        } else if let Some(bindings) =
            QueryState::<(Entity, &Water3d, &WaterPlanarReflection)>::try_new(world)
        {
            exclusions.0.extend(
                bindings
                    .iter_manual(world)
                    .filter_map(|(entity, _, binding)| {
                        (binding.0 == self.target.image()).then_some(entity)
                    }),
            );
        }
        let mut producer = world
            .get_entity_mut(self.camera_entity)
            .map_err(|_| PlanarReflectionError::MissingCamera)?;
        let consumer_changed = producer
            .get::<ReflectionConsumer>()
            .is_some_and(|previous| *previous != consumer);
        producer.insert((
            Camera {
                enabled: false,
                target: plan.view.target,
                pipeline: nara_render_data::CameraPipeline::Pbr3d(
                    nara_render_data::Pbr3dCameraConfig {
                        exposure: plan.exposure_ev,
                        history_cut: None,
                        ..config
                    },
                ),
                viewport: None,
                normalized_viewport: None,
                render_layers: plan.layers,
                ..main_camera
            },
            PlanarReflectionGuard,
            consumer,
            exclusions,
        ));
        if consumer_changed {
            producer.insert((CameraCut3d::default(), CameraLightingCut3d::default()));
        } else {
            // Keep the last forwarded revisions as watermarks across extraction retries.
            if let Some(cut) = geometry_cut
                && producer
                    .get::<CameraCut3d>()
                    .is_none_or(|previous| previous.revision() < cut.revision())
            {
                producer.insert(cut);
            }
            if let Some(cut) = lighting_cut
                && producer
                    .get::<CameraLightingCut3d>()
                    .is_none_or(|previous| previous.revision() < cut.revision())
            {
                producer.insert(cut);
            }
        }
        producer.remove::<(AutoExposure3d, TemporalJitter3d)>();
        let overrides = producer
            .get::<PlanarReflectionEnvironmentOverrides>()
            .copied()
            .unwrap_or_default();
        producer.insert(nara_render_3d::PbrViewInheritance {
            consumer: main.id,
            camera: main.camera_entity,
            override_fog: overrides.fog,
        });
        let mut inherit = EnvironmentInheritance {
            world,
            main: main.camera_entity,
            producer: self.camera_entity,
        };
        inherit.component::<AtmosphericSky3d>(overrides.atmospheric_sky);
        inherit.component::<Skybox>(overrides.skybox);
        inherit.component::<ProceduralSky>(overrides.skybox);
        inherit.component::<EnvironmentMap>(overrides.environment_map);
        inherit.component::<EnvironmentMapSource>(overrides.environment_map);
        inherit.component::<EnvironmentSettings3d>(overrides.environment_settings);
        Ok(plan)
    }
}

fn manage_reflection_camera(mut world: DeferredWorld<'_>, context: HookContext) {
    let Some(rig) = world.get::<WaterPlanarReflectionRig3d>(context.entity) else {
        return;
    };
    // Retirement waits for extraction so another owner (including a disabled one) can keep it.
    let (camera, image, view) = (rig.camera_entity, rig.target.image(), rig.view_id);
    if let Some(mut owned) = world.get_mut::<OwnedPlanarReflectionCamera>(camera)
        && owned.matches(image, view)
    {
        owned.managed = true;
    }
}

fn valid_producer(world: &World, rig: &WaterPlanarReflectionRig3d) -> bool {
    world
        .get::<OwnedPlanarReflectionCamera>(rig.camera_entity)
        .is_some_and(|owned| owned.matches(rig.target.image(), rig.view_id))
}

type ReflectionReceiverQuery = (
    Entity,
    &'static Water3d,
    &'static WaterPlanarReflection,
    Option<&'static GlobalTransform>,
    Option<&'static InheritedVisibility>,
);

const PLANE_ORIGIN_TOLERANCE_SQ: f32 = 1e-6;
const PLANE_NORMAL_MIN_DOT: f32 = 0.9999;
const CAMERA_JUMP_DISTANCE_SQ: f32 = 1.5 * 1.5;
const CAMERA_JUMP_MIN_COS: f32 = 0.965_925_8; // cos(15 deg)
const PROJECTION_DIFF_TOLERANCE: f32 = 0.05;
const EXPOSURE_EV_TOLERANCE: f32 = 0.25;

#[derive(Clone, Copy, Debug)]
struct ReflectionCadenceSnapshot {
    consumer_camera: Entity,
    consumer_view: RenderViewId,
    consumer_target: RenderTarget,
    extent: Extent2d,
    plane_origin: Vec3,
    plane_normal: Vec3,
    reflection_layer_exclude: RenderLayers,
    main_layers: RenderLayers,
    camera_eye: Vec3,
    camera_forward: Vec3,
    camera_up: Vec3,
    projection: Mat4,
    exposure_ev: f32,
    geometry_cut_revision: Option<u64>,
    lighting_cut_revision: Option<u64>,
}

impl ReflectionCadenceSnapshot {
    fn matches_without_invalidation(self, previous: Self) -> bool {
        if self.consumer_camera != previous.consumer_camera
            || self.consumer_view != previous.consumer_view
            || self.consumer_target != previous.consumer_target
            || self.extent != previous.extent
            || self.reflection_layer_exclude != previous.reflection_layer_exclude
            || self.main_layers != previous.main_layers
            || self.geometry_cut_revision != previous.geometry_cut_revision
            || self.lighting_cut_revision != previous.lighting_cut_revision
        {
            return false;
        }
        let plane_delta_sq = (self.plane_origin - previous.plane_origin).length_squared();
        if !plane_delta_sq.is_finite() || plane_delta_sq > PLANE_ORIGIN_TOLERANCE_SQ {
            return false;
        }
        if self.plane_normal.dot(previous.plane_normal) < PLANE_NORMAL_MIN_DOT {
            return false;
        }
        let eye_delta_sq = (self.camera_eye - previous.camera_eye).length_squared();
        if !eye_delta_sq.is_finite() || eye_delta_sq > CAMERA_JUMP_DISTANCE_SQ {
            return false;
        }
        if self.camera_forward.dot(previous.camera_forward) < CAMERA_JUMP_MIN_COS
            || self.camera_up.dot(previous.camera_up) < CAMERA_JUMP_MIN_COS
        {
            return false;
        }
        if (self.exposure_ev - previous.exposure_ev).abs() > EXPOSURE_EV_TOLERANCE {
            return false;
        }
        let current_cols = self.projection.to_cols_array();
        let prev_cols = previous.projection.to_cols_array();
        current_cols
            .into_iter()
            .zip(prev_cols)
            .all(|(a, b)| (a - b).abs() <= PROJECTION_DIFF_TOLERANCE)
    }
}

#[derive(Clone, Copy, Debug)]
struct ReflectionCadenceState {
    snapshot: ReflectionCadenceSnapshot,
    skipped_frames: u32,
}

impl ReflectionCadenceState {
    fn can_skip(self, current: ReflectionCadenceSnapshot, interval: u32) -> bool {
        interval > 1
            && self.skipped_frames.saturating_add(1) < interval
            && current.matches_without_invalidation(self.snapshot)
    }
}

fn capture_cadence_snapshot(
    world: &World,
    main: &ExtractedView,
    rig: &WaterPlanarReflectionRig3d,
) -> Option<ReflectionCadenceSnapshot> {
    let mapping = main.mapping_3d()?;
    let camera_eye = mapping.camera_world_position()?;
    let basis = mapping.world_to_view_normal_matrix()?.transpose();
    let projection = mapping.view_to_clip_matrix()?;
    let plane_normal = rig.plane_normal.try_normalize()?;
    let camera_forward = (-basis.z_axis).try_normalize()?;
    let camera_up = basis.y_axis.try_normalize()?;
    let main_camera = world
        .get::<Camera>(main.camera_entity)
        .and_then(Camera::pbr)
        .copied()
        .unwrap_or_default();
    let main_layers = RenderLayers::from_mask(main.view_layers);
    let exposure_ev = if main_camera.exposure.is_finite() {
        main_camera.exposure.clamp(-32.0, 32.0)
    } else {
        0.0
    };
    let geometry_cut_revision = main_camera
        .history_cut
        .into_iter()
        .chain(world.get::<CameraCut3d>(main.camera_entity).copied())
        .map(CameraCut3d::revision)
        .max();
    let lighting_cut_revision = world
        .get::<CameraLightingCut3d>(main.camera_entity)
        .copied()
        .map(CameraLightingCut3d::revision);
    if !camera_eye.is_finite() || !rig.plane_origin.is_finite() || !projection.is_finite() {
        return None;
    }
    Some(ReflectionCadenceSnapshot {
        consumer_camera: main.camera_entity,
        consumer_view: main.id,
        consumer_target: main.target,
        extent: rig.target.extent(),
        plane_origin: rig.plane_origin,
        plane_normal,
        reflection_layer_exclude: rig.reflection_layer_exclude,
        main_layers,
        camera_eye,
        camera_forward,
        camera_up,
        projection,
        exposure_ev,
        geometry_cut_revision,
        lighting_cut_revision,
    })
}

#[derive(Default)]
struct ReflectionReceivers {
    surfaces: Vec<Surface<Water3d>>,
    exclusions: Vec<Entity>,
}

#[derive(Default, Resource)]
struct ManagedPlanarReflections {
    rigs_query: CachedQuery<(Entity, &'static WaterPlanarReflectionRig3d)>,
    owned_cameras_query: CachedQuery<
        (Entity, &'static OwnedPlanarReflectionCamera),
        nara_ecs::Allow<nara_ecs::Disabled>,
    >,
    receivers_query: CachedQuery<ReflectionReceiverQuery>,
    active_consumers: HashMap<Handle<RenderImage2d>, RenderTarget>,
    owned_cameras: HashMap<Handle<RenderImage2d>, Entity>,
    cadence: HashMap<Handle<RenderImage2d>, ReflectionCadenceState>,
    rigs_scratch: Vec<(Entity, WaterPlanarReflectionRig3d)>,
    receivers: HashMap<Handle<RenderImage2d>, ReflectionReceivers>,
    seen_images: HashSet<Handle<RenderImage2d>>,
    seen_views: HashSet<RenderViewId>,
    extra_views: Vec<ExtractedView>,
}

pub(crate) fn install_planar_reflection_extraction(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<ManagedPlanarReflections>()?
        .init_resource::<RenderImageTargets>()?
        // Reflection cameras require both resolved canvas extents and propagated sky lights.
        .configure_sets(
            CoreStage::Extract,
            nara_render_core::CameraCanvasSet::Resolve
                .before(nara_scene::spatial::SpatialExtractSet::Sky),
        )?
        .add_systems(
            WorldOriginRebase,
            rebase_planar_reflection_rigs
                .in_set(OriginRebaseHandlerSet::World)
                .after(crate::interactors::rebase_interactors),
        )?
        .add_systems(
            CoreStage::Extract,
            extract_planar_reflections
                .in_set(RenderExtractSet::AdditionalViews)
                .in_set(SpatialSet::PlanarReflectionViews),
        )?;
    Ok(())
}

fn rebase_planar_reflection_rigs(
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
    mut rigs: Query<(Entity, &mut WaterPlanarReflectionRig3d)>,
    mut managed: Option<ResMut<ManagedPlanarReflections>>,
) {
    for (entity, mut rig) in &mut rigs {
        let plane_origin = poses.translate_position(entity, rig.plane_origin, -event.delta);
        if plane_origin != rig.plane_origin {
            rig.plane_origin = plane_origin;
        }
    }
    if let Some(managed) = managed.as_deref_mut() {
        managed.cadence.clear();
    }
}

impl ManagedPlanarReflections {
    fn stale_images(&self) -> Vec<Handle<RenderImage2d>> {
        let mut images: Vec<_> = self
            .active_consumers
            .keys()
            .chain(self.owned_cameras.keys())
            .copied()
            .filter(|image| !self.seen_images.contains(image))
            .collect();
        images.sort_unstable_by_key(|image| {
            (
                self.owned_cameras.get(image).map(|camera| camera.to_bits()),
                *image,
            )
        });
        images.dedup();
        images
    }
}

fn extract_planar_reflections(world: &mut World) {
    let mut managed = world
        .remove_resource::<ManagedPlanarReflections>()
        .unwrap_or_default();
    managed.rigs_scratch.clear();
    managed.rigs_scratch.extend(
        managed
            .rigs_query
            .iter(world)
            .filter(|(_, rig)| {
                valid_producer(world, rig)
                    && world.get::<nara_ecs::Disabled>(rig.camera_entity).is_none()
            })
            .map(|(entity, rig)| (entity, rig.clone())),
    );
    // Also discover owned cameras whose rig was dropped before its first successful extract.
    for (entity, owned) in managed.owned_cameras_query.iter(world) {
        // Rebuilding a bundle from a descriptor can replace its original policy Arc.
        let key = (owned.image, owned.view_id, entity);
        if owned.managed
            || !POLICIES
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&key)
                .is_some_and(|policy| policy.strong_count() > 0)
        {
            managed.owned_cameras.entry(owned.image).or_insert(entity);
        }
    }

    if managed.rigs_scratch.is_empty()
        && managed.active_consumers.is_empty()
        && managed.owned_cameras.is_empty()
    {
        world.insert_resource(managed);
        return;
    }

    managed
        .rigs_scratch
        .sort_unstable_by_key(|(entity, _)| *entity);
    managed.seen_images.clear();
    for (_, rig) in &managed.rigs_scratch {
        let image = rig.target.image();
        managed.seen_images.insert(image);
        // An in-place component edit bypasses the insertion hook.
        if let std::collections::hash_map::Entry::Vacant(entry) = managed.owned_cameras.entry(image)
            && let Some(mut producer) =
                world.get_mut::<OwnedPlanarReflectionCamera>(rig.camera_entity)
        {
            producer.managed = true;
            entry.insert(rig.camera_entity);
        }
    }

    let stale_images = managed.stale_images();
    if !stale_images.is_empty() {
        // A disabled rig still owns its producer. Only the default query above may schedule
        // a draw. Look through disabling filters only when an image would be retired.
        let all_rigs = nara_ecs::query_including_disabled::<&WaterPlanarReflectionRig3d, ()>(world);
        managed.seen_images.extend(
            all_rigs
                .iter_manual(world)
                .filter(|rig| valid_producer(world, rig))
                .map(|rig| rig.target.image()),
        );
        for image in stale_images {
            let permanent = !managed.seen_images.contains(&image);
            retire_managed_reflection(world, &mut managed, image, permanent);
        }
    }

    if managed.rigs_scratch.is_empty() {
        world.insert_resource(managed);
        return;
    }

    let Some(mut three_d_views) = world
        .get_resource::<AdditionalViews>()
        .and_then(|views| views.views(ViewDimension::ThreeD))
        .map(<[ExtractedView]>::to_vec)
    else {
        for image in managed.seen_images.clone() {
            retire_managed_reflection(world, &mut managed, image, false);
        }
        world.insert_resource(managed);
        return;
    };
    three_d_views.sort_unstable_by_key(|view| (view.order, view.camera_entity, view.id));

    let environment = EnvironmentSnapshot3d::capture(world);
    let wakes = super::wake_count(super::world_interactor_samples(world));
    managed.receivers.retain(|image, group| {
        group.surfaces.clear();
        group.exclusions.clear();
        managed.seen_images.contains(image)
    });
    for (entity, water, binding, pose, visibility) in managed.receivers_query.iter(world) {
        if !managed.seen_images.contains(&binding.0) {
            continue;
        }
        let receivers = managed.receivers.entry(binding.0).or_default();
        receivers.exclusions.push(entity);
        let Some(pose) = pose else {
            continue;
        };
        if visibility.is_some_and(|v| !v.get()) || !water.has_surface() {
            continue;
        }
        let pose = world
            .get_resource::<nara_render_data::CameraPresentationPoses>()
            .map_or_else(|| pose.affine(), |poses| poses.resolve(entity, pose));
        if let Some(surface) = Surface::new(entity, *water, pose) {
            receivers.surfaces.push(surface);
        }
    }

    enum ExtractedRigOutcome {
        Refreshed(
            Box<PlanarReflectionView3d>,
            Option<ReflectionCadenceSnapshot>,
        ),
        Reused(PlanarReflection),
    }

    managed.seen_images.clear();
    managed.seen_views.clear();
    managed.extra_views.clear();
    let rigs_len = managed.rigs_scratch.len();
    for idx in 0..rigs_len {
        let (owner, rig) = &managed.rigs_scratch[idx];
        let image = rig.target.image();
        if !managed.seen_images.insert(image) || !managed.seen_views.insert(rig.view_id) {
            continue;
        }
        // Remove our previous edge before checking independent same-frame readers.
        let external = if let Some(mut targets) = world.get_resource_mut::<RenderImageTargets>() {
            if let Some(consumer) = managed.active_consumers.remove(&image) {
                targets.remove_dependency(RenderTargetDependency {
                    producer: image,
                    consumer,
                });
            }
            targets.has_dependents(image)
        } else {
            false
        };
        let forced = external || world.get::<AlwaysRenderPlanarReflection>(*owner).is_some();
        let interval = world
            .get::<RigOwner>(*owner)
            .filter(|lease| lease.0.key == rig.key())
            .map_or_else(
                || rig.refresh_policy(),
                |lease| {
                    *lease
                        .0
                        .refresh
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                },
            )
            .effective_interval();
        let receivers = managed.receivers.get(&image);
        let mut outcome = None;
        for view in &three_d_views {
            if world
                .get::<PlanarReflectionGuard>(view.camera_entity)
                .is_some()
                || view.camera_entity == rig.camera_entity
                || view.target == RenderTarget::Image(image)
                || view.id == rig.view_id
            {
                continue;
            }
            let visibility = nara_render_3d::ViewVisibility::capture(world, view);
            let frustum = SurfaceFrustum::new(view);
            if !forced
                && !receivers
                    .into_iter()
                    .flat_map(|group| &group.surfaces)
                    .any(|surface| {
                        visibility.sees(surface.entity, surface.component.render_layers)
                            && frustum
                                .as_ref()
                                .is_none_or(|f| water_visible(f, surface, environment, wakes))
                    })
            {
                continue;
            }
            let Ok(plan) = plan_planar_reflection_view(world, view, rig) else {
                continue;
            };
            let snapshot = capture_cadence_snapshot(world, view, rig);
            if !external
                && interval > 1
                && let Some(snapshot) = snapshot
                && let Some(previous) = managed.cadence.get(&image)
                && previous.can_skip(snapshot, interval)
                && let Some(reused) =
                    world
                        .get_resource::<WaterPlanarReflections>()
                        .and_then(|reflections| {
                            reflections.live_history(image, rig.target.extent(), view.id)
                        })
            {
                outcome = Some(ExtractedRigOutcome::Reused(reused));
                break;
            }
            if let Ok(plan) = rig.prepare_extracted_reflection_view(
                world,
                view,
                plan,
                receivers.map_or(&[], |group| group.exclusions.as_slice()),
                interval > 1,
            ) {
                outcome = Some(ExtractedRigOutcome::Refreshed(Box::new(plan), snapshot));
                break;
            }
        }

        match outcome {
            Some(ExtractedRigOutcome::Refreshed(plan, snapshot)) => {
                let mut targets = world.get_resource_or_init::<RenderImageTargets>();
                targets.insert(plan.target);
                targets.set_state(image, ImageTargetState::Active);
                targets.add_dependency(plan.dependency);
                managed
                    .active_consumers
                    .insert(image, plan.dependency.consumer);
                if interval > 1
                    && let Some(snapshot) = snapshot
                {
                    managed.cadence.insert(
                        image,
                        ReflectionCadenceState {
                            snapshot,
                            skipped_frames: 0,
                        },
                    );
                } else {
                    managed.cadence.remove(&image);
                }
                managed.extra_views.push(plan.view);
            }
            Some(ExtractedRigOutcome::Reused(reused)) => {
                if let Some(state) = managed.cadence.get_mut(&image) {
                    state.skipped_frames = state.skipped_frames.saturating_add(1);
                }
                if let Some(mut targets) = world.get_resource_mut::<RenderImageTargets>() {
                    targets.set_state(image, ImageTargetState::Retained);
                }
                world
                    .get_resource_or_init::<WaterPlanarReflections>()
                    .0
                    .insert(image, reused);
            }
            None => {
                retire_managed_reflection(world, &mut managed, image, false);
            }
        }
    }

    if !managed.extra_views.is_empty() {
        world
            .resource_mut::<AdditionalViews>()
            .extend(ViewDimension::ThreeD, managed.extra_views.drain(..));
    }
    world.insert_resource(managed);
}

fn retire_managed_reflection(
    world: &mut World,
    managed: &mut ManagedPlanarReflections,
    image: Handle<RenderImage2d>,
    permanent: bool,
) {
    managed.cadence.remove(&image);
    if let Some(mut targets) = world.get_resource_mut::<RenderImageTargets>() {
        if let Some(prev_consumer) = managed.active_consumers.remove(&image) {
            targets.remove_dependency(RenderTargetDependency {
                producer: image,
                consumer: prev_consumer,
            });
        }
        // A registered external reader still needs a packet even if the rig
        // has no eligible source view. An active target clears without views.
        let state = if permanent {
            ImageTargetState::Removed
        } else if targets.has_dependents(image) {
            ImageTargetState::Active
        } else {
            ImageTargetState::Dormant
        };
        targets.set_state(image, state);
    } else {
        managed.active_consumers.remove(&image);
    }
    if let Some(mut reflections) = world.get_resource_mut::<WaterPlanarReflections>() {
        reflections.remove(image);
    }
    if permanent
        && let Some(camera) = managed.owned_cameras.remove(&image)
        && world
            .get::<OwnedPlanarReflectionCamera>(camera)
            .is_some_and(|owned| owned.image == image)
    {
        let _ = world.despawn(camera);
    }
}

struct EnvironmentInheritance<'a> {
    world: &'a mut World,
    main: Entity,
    producer: Entity,
}

impl EnvironmentInheritance<'_> {
    fn component<T: Component + Clone>(&mut self, overridden: bool) {
        if !overridden {
            let inherited = self.world.get::<T>(self.main).cloned();
            let mut producer = self.world.entity_mut(self.producer);
            if let Some(value) = inherited {
                producer.insert(value);
            } else {
                producer.remove::<T>();
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct CachedReflectionOutput {
    consumer: RenderViewId,
    pub(super) device: wgpu::Device,
    pub(super) output: WgpuImageOutput,
    pub(super) extent: Extent2d,
    pub(super) exposure: f32,
}

impl CachedReflectionOutput {
    pub(super) fn new(
        consumer: RenderViewId,
        device: wgpu::Device,
        output: WgpuImageOutput,
        exposure: f32,
    ) -> Self {
        let extent = output.extent();
        Self {
            consumer,
            device,
            output,
            extent,
            exposure: if exposure.is_normal() && exposure > 0.0 {
                exposure
            } else {
                1.0
            },
        }
    }
}

#[derive(Clone)]
enum ReflectionHistoryEntry {
    Gpu(CachedReflectionOutput),
    #[cfg(test)]
    MockLive {
        consumer: RenderViewId,
        extent: Extent2d,
    },
}

#[derive(Default)]
pub(super) struct ReflectionHistoryCache {
    entries: HashMap<Handle<RenderImage2d>, ReflectionHistoryEntry>,
}

impl ReflectionHistoryCache {
    pub(super) fn store_gpu(
        &mut self,
        image: Handle<RenderImage2d>,
        cached: CachedReflectionOutput,
    ) {
        if cached.output.extent() == cached.extent
            && cached
                .output
                .native_texture()
                .is_some_and(|texture| texture.format() == WgpuImageOutput::HDR_FORMAT)
        {
            self.entries
                .insert(image, ReflectionHistoryEntry::Gpu(cached));
        } else {
            self.entries.remove(&image);
        }
    }

    pub(super) fn remove(&mut self, image: Handle<RenderImage2d>) {
        self.entries.remove(&image);
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }

    #[cfg(test)]
    pub(super) fn insert_mock_live(
        &mut self,
        image: Handle<RenderImage2d>,
        extent: Extent2d,
        consumer: RenderViewId,
    ) {
        self.entries
            .insert(image, ReflectionHistoryEntry::MockLive { extent, consumer });
    }

    fn live_reflection(
        &mut self,
        image: Handle<RenderImage2d>,
        expected_extent: Extent2d,
        consumer: RenderViewId,
    ) -> Option<PlanarReflection> {
        let valid = match self.entries.get(&image) {
            Some(ReflectionHistoryEntry::Gpu(entry)) => {
                entry.consumer == consumer
                    && entry.extent == expected_extent
                    && entry.output.extent() == expected_extent
                    && reflection_is_live(&entry.output)
                    && entry
                        .output
                        .native_texture()
                        .is_some_and(|texture| texture.format() == WgpuImageOutput::HDR_FORMAT)
            }
            #[cfg(test)]
            Some(ReflectionHistoryEntry::MockLive {
                extent,
                consumer: owner,
            }) => *owner == consumer && *extent == expected_extent,
            None => false,
        };
        if !valid {
            self.entries.remove(&image);
            return None;
        }
        match self.entries.get(&image)? {
            ReflectionHistoryEntry::Gpu(entry) => Some(PlanarReflection::Cached(entry.clone())),
            #[cfg(test)]
            ReflectionHistoryEntry::MockLive { .. } => Some(PlanarReflection::MockReused(consumer)),
        }
    }
}

#[derive(Clone)]
pub(super) enum PlanarReflection {
    Frame {
        consumer: RenderViewId,
        generation: RenderFrameSourceGeneration,
        frame_index: u64,
        exposure: f32,
    },
    Extracted {
        consumer: RenderViewId,
        exposure: f32,
        cache_history: bool,
    },
    Published {
        device: wgpu::Device,
        output: WgpuImageOutput,
        exposure: f32,
    },
    #[cfg(test)]
    MockReused(RenderViewId),
    Cached(CachedReflectionOutput),
}

impl PlanarReflection {
    pub(super) fn allows_view(&self, view: RenderViewId) -> bool {
        match self {
            Self::Frame { consumer, .. } | Self::Extracted { consumer, .. } => *consumer == view,
            Self::Cached(entry) => entry.consumer == view,
            Self::Published { .. } => true,
            #[cfg(test)]
            Self::MockReused(consumer) => *consumer == view,
        }
    }

    pub(super) fn sample<'a>(
        &'a self,
        packet: &'a RenderFramePacket,
        image: Handle<RenderImage2d>,
        view: RenderViewId,
        gpu: &wgpu::Device,
    ) -> Option<(&'a WgpuImageOutput, f32)> {
        if !self.allows_view(view) {
            return None;
        }
        match self {
            Self::Cached(entry) if &entry.device == gpu && reflection_is_live(&entry.output) => {
                Some((&entry.output, entry.exposure))
            }
            Self::Frame {
                consumer: _,
                generation,
                frame_index,
                exposure,
            } if (*generation, *frame_index)
                == (packet.source_generation(), packet.frame_index()) =>
            {
                Some((packet.frame_image_output(image)?, *exposure))
            }
            Self::Extracted { exposure, .. } => {
                Some((packet.frame_image_output(image)?, *exposure))
            }
            Self::Published {
                device,
                output,
                exposure,
            } if device == gpu && reflection_is_live(output) => Some((output, *exposure)),
            _ => None,
        }
    }

    pub(super) fn caches_history(&self) -> bool {
        matches!(
            self,
            Self::Extracted {
                cache_history: true,
                ..
            }
        )
    }

    pub(super) fn retains_published_output(&self) -> bool {
        matches!(self, Self::Published { .. } | Self::Cached(_))
    }
}

/// Planar reflection inputs registered by a rig or supplied explicitly by the game.
/// Water uses its environment and local reflection probes when an input is unavailable.
#[derive(Default, Resource)]
pub struct WaterPlanarReflections(
    pub(super) HashMap<Handle<RenderImage2d>, PlanarReflection>,
    pub(super) Arc<Mutex<ReflectionHistoryCache>>,
);

impl WaterPlanarReflections {
    pub(super) fn history_handle(&self) -> Arc<Mutex<ReflectionHistoryCache>> {
        Arc::clone(&self.1)
    }

    fn live_history(
        &self,
        image: Handle<RenderImage2d>,
        expected_extent: Extent2d,
        consumer: RenderViewId,
    ) -> Option<PlanarReflection> {
        self.1
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .live_reflection(image, expected_extent, consumer)
    }

    pub fn publish(
        &mut self,
        image: Handle<RenderImage2d>,
        output: WgpuImageOutput,
        gpu: &GpuContext,
    ) -> Result<(), WgpuRenderError> {
        self.publish_with_exposure(image, output, gpu, 1.0)
    }

    /// Publishes an image and the producer's linear brightness multiplier (`2^EV`). Use an
    /// image target with post-processing disabled to preserve exposure-scaled scene radiance.
    /// Invalid multipliers fall back to unit exposure.
    pub fn publish_with_exposure(
        &mut self,
        image: Handle<RenderImage2d>,
        output: WgpuImageOutput,
        gpu: &GpuContext,
        producer_exposure: f32,
    ) -> Result<(), WgpuRenderError> {
        self.1
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(image);
        if output
            .producer()
            .is_none_or(|producer| producer.ticket().epoch != gpu.epoch())
            || !reflection_is_live(&output)
        {
            self.0.remove(&image);
            return Err(WgpuRenderError::StaleSubmission);
        }
        self.0.insert(
            image,
            PlanarReflection::Published {
                device: gpu.device().clone(),
                output,
                exposure: if producer_exposure.is_normal() && producer_exposure > 0.0 {
                    producer_exposure
                } else {
                    1.0
                },
            },
        );
        Ok(())
    }

    pub fn remove(&mut self, image: Handle<RenderImage2d>) -> Option<WgpuImageOutput> {
        self.1
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(image);
        match self.0.remove(&image)? {
            PlanarReflection::Published { output, .. } => Some(output),
            PlanarReflection::Cached(entry) => Some(entry.output),
            PlanarReflection::Frame { .. } | PlanarReflection::Extracted { .. } => None,
            #[cfg(test)]
            PlanarReflection::MockReused(_) => None,
        }
    }
}

fn reflection_is_live(output: &WgpuImageOutput) -> bool {
    output.native_view().is_some()
        && output.producer().is_some_and(|producer| {
            matches!(
                producer.status(),
                GpuWorkStatus::Pending | GpuWorkStatus::Complete
            )
        })
}

#[cfg(test)]
#[path = "../../tests/unit/water_reflection.rs"]
mod tests;
