use std::collections::{HashMap, HashSet};

use nara_app::{App, CoreStage, PluginError};
use nara_asset::Handle;
use nara_core::{Color, Mat4, Vec3, Vec4, ViewMapping3d, ViewportRect};
use nara_ecs::{Component, Entity, IntoScheduleConfigs, QueryState, Resource, World};
use nara_render_3d::{
    AtmosphericSky3d, AutoExposure3d, Camera3d, EnvironmentMap, EnvironmentSettings3d, Fog3d,
    Skybox,
};
use nara_render_core::{
    Extent2d, ExtractedView, PostProcessMode, RenderFramePacket, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderImageTargets, RenderTarget, RenderTargetDependency,
    RenderViewId, ViewDimension,
    gpu::{GpuContext, GpuWorkStatus, WgpuImageOutput, WgpuRenderError},
    view::{AdditionalViews, RenderExtractSet},
};
use nara_render_data::{RenderLayers, TemporalJitter3d};
use thiserror::Error;

use super::Water3d;

/// Runtime binding to a mirrored camera's image target.
#[derive(Clone, Copy, Debug, Component)]
#[require(Water3d)]
pub struct WaterPlanarReflection(pub Handle<RenderImage2d>);

/// Marks an auxiliary camera at reflection depth one.
#[derive(Clone, Copy, Debug, Default, Component)]
pub struct PlanarReflectionGuard;

/// A persistent camera and image target for one planar reflection.
///
/// Spawn this component in an [`App`] with [`crate::World3dRenderPlugin`] for automatic
/// single-submission HDR reflection extraction, or call [`Self::prepare_reflection_view`]
/// directly when assembling a custom [`nara_render_core::RenderFrameBuilder`] batch.
#[derive(Clone, Copy, Debug, Component)]
pub struct WaterPlanarReflectionRig3d {
    pub plane_origin: Vec3,
    /// Unit length is recovered when planning. The normal points to the retained half-space.
    pub plane_normal: Vec3,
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
    pub skybox: bool,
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
    let layers = world
        .get::<RenderLayers>(main.camera_entity)
        .copied()
        .unwrap_or_default();
    let mut exclude = rig.reflection_layer_exclude;
    if let Some(bindings) = QueryState::<(&Water3d, &WaterPlanarReflection)>::try_new(world) {
        for (water, binding) in bindings.iter_manual(world) {
            if binding.0 == rig.target.image() {
                exclude = exclude.union(water.render_layers);
            }
        }
    }
    let exposure_ev = world
        .get::<Camera3d>(main.camera_entity)
        .map_or(0.0, |camera| camera.exposure);
    Ok(PlanarReflectionView3d {
        view: ExtractedView::from_camera(
            rig.view_id,
            rig.camera_entity,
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
        layers: RenderLayers::from_bits(layers.bits() & !exclude.bits()),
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
    pub fn create(
        world: &mut World,
        plane_origin: Vec3,
        plane_normal: Vec3,
        extent: Extent2d,
    ) -> Result<Self, PlanarReflectionError> {
        let image = RenderImage2d::allocate_handle()
            .map_err(|_| PlanarReflectionError::TargetAllocation)?;
        let target = RenderImagePacket::new(image, extent)
            .map_err(|_| PlanarReflectionError::TargetAllocation)?
            .with_hdr()
            .with_post_process_mode(PostProcessMode::Disabled);
        let view_id = RenderViewId::try_acquire().ok_or(PlanarReflectionError::TargetAllocation)?;
        let camera_entity = world
            .spawn((
                Camera3d {
                    enabled: false,
                    ..Default::default()
                },
                PlanarReflectionGuard,
            ))
            .id();
        Ok(Self {
            plane_origin,
            plane_normal,
            reflection_layer_exclude: RenderLayers::NONE,
            target,
            camera_entity,
            view_id,
        })
    }

    /// Configures a receiver and excludes all layers on which it draws from the producer view.
    /// Reserve a dedicated water layer to preserve other draws in the same main view.
    pub fn bind_water(&mut self, water: &mut Water3d) -> WaterPlanarReflection {
        self.reflection_layer_exclude = self.reflection_layer_exclude.union(water.render_layers);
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
    ) -> Result<PlanarReflectionView3d, PlanarReflectionError> {
        let plan = self.configure_producer_camera(world, main)?;
        world.resource_mut::<WaterPlanarReflections>().0.insert(
            plan.target.image(),
            PlanarReflection::Extracted {
                consumer: main.id,
                exposure: plan.exposure_ev.exp2(),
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
        let main_camera = world
            .get::<Camera3d>(main.camera_entity)
            .copied()
            .unwrap_or_default();
        let mut producer = world
            .get_entity_mut(self.camera_entity)
            .map_err(|_| PlanarReflectionError::MissingCamera)?;
        producer.insert((
            Camera3d {
                enabled: false,
                target: plan.view.target,
                exposure: plan.exposure_ev,
                viewport: None,
                normalized_viewport: None,
                ..main_camera
            },
            plan.layers,
            PlanarReflectionGuard,
        ));
        producer.remove::<(AutoExposure3d, TemporalJitter3d)>();
        let overrides = producer
            .get::<PlanarReflectionEnvironmentOverrides>()
            .copied()
            .unwrap_or_default();
        let mut inherit = EnvironmentInheritance {
            world,
            main: main.camera_entity,
            producer: self.camera_entity,
        };
        inherit.component::<AtmosphericSky3d>(overrides.atmospheric_sky);
        inherit.component::<Skybox>(overrides.skybox);
        inherit.component::<EnvironmentMap>(overrides.environment_map);
        inherit.component::<EnvironmentSettings3d>(overrides.environment_settings);
        inherit.component::<Fog3d>(overrides.fog);
        Ok(plan)
    }
}

#[derive(Default, Resource)]
struct ManagedPlanarReflections(HashMap<Handle<RenderImage2d>, RenderTarget>);

pub(crate) fn install_planar_reflection_extraction(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<ManagedPlanarReflections>()?
        .init_resource::<RenderImageTargets>()?
        .add_systems(
            CoreStage::Extract,
            extract_planar_reflections
                .in_set(RenderExtractSet::AdditionalViews)
                .after(RenderExtractSet::Camera3d),
        )?;
    Ok(())
}

fn extract_planar_reflections(world: &mut World) {
    let Some(three_d_views) = world
        .get_resource::<AdditionalViews>()
        .and_then(|views| views.views(ViewDimension::ThreeD))
        .map(<[ExtractedView]>::to_vec)
    else {
        return;
    };

    let rigs: Vec<WaterPlanarReflectionRig3d> =
        if let Some(query) = QueryState::<&WaterPlanarReflectionRig3d>::try_new(world) {
            query.iter_manual(world).copied().collect()
        } else {
            Vec::new()
        };

    let active_images: HashSet<Handle<RenderImage2d>> =
        rigs.iter().map(|rig| rig.target.image()).collect();
    let stale_images: Vec<Handle<RenderImage2d>> = world
        .get_resource::<ManagedPlanarReflections>()
        .map(|managed| {
            managed
                .0
                .keys()
                .copied()
                .filter(|image| !active_images.contains(image))
                .collect()
        })
        .unwrap_or_default();
    for image in stale_images {
        retire_managed_reflection(world, image);
    }
    if rigs.is_empty() {
        return;
    }

    let mut water_layers: HashMap<Handle<RenderImage2d>, RenderLayers> = HashMap::new();
    if let Some(query) = QueryState::<(&Water3d, &WaterPlanarReflection)>::try_new(world) {
        for (water, binding) in query.iter_manual(world) {
            water_layers
                .entry(binding.0)
                .and_modify(|layers| *layers = layers.union(water.render_layers))
                .or_insert(water.render_layers);
        }
    }

    let mut extra_views = Vec::with_capacity(rigs.len());
    for rig in rigs {
        let image = rig.target.image();
        let required_layers = water_layers.get(&image).copied();
        let main = three_d_views.iter().find(|view| {
            if world
                .get::<PlanarReflectionGuard>(view.camera_entity)
                .is_some()
                || view.camera_entity == rig.camera_entity
                || view.target == RenderTarget::Image(image)
                || view.id == rig.view_id
            {
                return false;
            }
            if let Some(required) = required_layers {
                let cam_layers = world
                    .get::<RenderLayers>(view.camera_entity)
                    .copied()
                    .unwrap_or_default();
                if (cam_layers.bits() & required.bits()) == 0 {
                    return false;
                }
            }
            true
        });

        let Some(main) = main else {
            retire_managed_reflection(world, image);
            continue;
        };
        match rig.prepare_extracted_reflection_view(world, main) {
            Ok(plan) => {
                let consumer_changed = world
                    .get_resource::<ManagedPlanarReflections>()
                    .and_then(|managed| managed.0.get(&image).copied())
                    .is_some_and(|prev| prev != plan.dependency.consumer);
                let mut targets = world.get_resource_or_init::<RenderImageTargets>();
                if consumer_changed {
                    targets.remove(image);
                }
                targets.insert(plan.target);
                targets.add_dependency(plan.dependency);
                world
                    .get_resource_or_init::<ManagedPlanarReflections>()
                    .0
                    .insert(image, plan.dependency.consumer);
                extra_views.push(plan.view);
            }
            Err(_) => retire_managed_reflection(world, image),
        }
    }

    if !extra_views.is_empty() {
        world
            .resource_mut::<AdditionalViews>()
            .extend(ViewDimension::ThreeD, extra_views);
    }
}

fn retire_managed_reflection(world: &mut World, image: Handle<RenderImage2d>) {
    if let Some(mut targets) = world.get_resource_mut::<RenderImageTargets>() {
        targets.remove(image);
    }
    if let Some(mut reflections) = world.get_resource_mut::<WaterPlanarReflections>() {
        reflections.remove(image);
    }
    if let Some(mut managed) = world.get_resource_mut::<ManagedPlanarReflections>() {
        managed.0.remove(&image);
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
    },
    Published {
        device: wgpu::Device,
        output: WgpuImageOutput,
        exposure: f32,
    },
}

impl PlanarReflection {
    pub(super) fn sample<'a>(
        &'a self,
        packet: &'a RenderFramePacket,
        image: Handle<RenderImage2d>,
        view: RenderViewId,
        gpu: &wgpu::Device,
    ) -> Option<(&'a WgpuImageOutput, f32)> {
        match self {
            Self::Frame {
                consumer,
                generation,
                frame_index,
                exposure,
            } if (*consumer, *generation, *frame_index)
                == (view, packet.source_generation(), packet.frame_index()) =>
            {
                Some((packet.frame_image_output(image)?, *exposure))
            }
            Self::Extracted { consumer, exposure } if *consumer == view => {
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
}

/// Planar reflection inputs registered by a rig or supplied explicitly by the game.
/// Water uses its environment and local reflection probes when an input is unavailable.
#[derive(Default, Resource)]
pub struct WaterPlanarReflections(pub(super) HashMap<Handle<RenderImage2d>, PlanarReflection>);

impl WaterPlanarReflections {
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
        match self.0.remove(&image)? {
            PlanarReflection::Published { output, .. } => Some(output),
            PlanarReflection::Frame { .. } | PlanarReflection::Extracted { .. } => None,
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
