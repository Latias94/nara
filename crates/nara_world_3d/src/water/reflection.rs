use std::collections::HashMap;

use nara_asset::Handle;
use nara_core::{Color, Mat4, Vec3, Vec4, ViewMapping3d, ViewportRect};
use nara_ecs::{Component, Entity, QueryState, Resource, World};
use nara_render_3d::{AutoExposure3d, Camera3d};
use nara_render_core::{
    ExtractedView, ExtractedViews, PostProcessMode, RenderFramePacketError,
    RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId,
    build_image_render_frame_packet,
    gpu::{
        GpuContext, GpuWorkStatus, RenderInput, RenderReport, Renderer, WgpuImageOutput,
        WgpuRenderError,
    },
};
use nara_render_data::{RenderLayers, TemporalJitter3d};
use thiserror::Error;

use super::Water3d;

/// Runtime binding to a mirrored camera's submitted image target.
#[derive(Clone, Copy, Debug, Component)]
#[require(Water3d)]
pub struct WaterPlanarReflection(pub Handle<RenderImage2d>);

/// Marks an auxiliary camera at reflection depth one.
#[derive(Clone, Copy, Debug, Default, Component)]
pub struct PlanarReflectionGuard;

/// A persistent camera and image target for one planar reflection.
/// Call [`Self::render_and_publish`] before rendering the consuming view.
#[derive(Clone, Copy, Debug)]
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
    pub layers: RenderLayers,
    pub world_from_camera: Mat4,
    pub projection: Mat4,
    pub exposure_ev: f32,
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
    #[error("planar reflection view did not produce an image packet")]
    MissingPacket,
    #[error(transparent)]
    Frame(#[from] RenderFramePacketError),
    #[error(transparent)]
    Gpu(#[from] WgpuRenderError),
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
            Some(main.load.clear_color().unwrap_or(Color::TRANSPARENT)),
        ),
        target: rig.target.with_post_process_mode(PostProcessMode::Disabled),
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
    /// Configures a receiver and excludes all layers on which it draws from the producer view.
    /// Reserve a dedicated water layer to preserve other draws in the same main view.
    pub fn bind_water(&mut self, water: &mut Water3d) -> WaterPlanarReflection {
        self.reflection_layer_exclude = self.reflection_layer_exclude.union(water.render_layers);
        water.planar_reflection_flip_x = true;
        WaterPlanarReflection(self.target.image())
    }

    /// Configures the dedicated producer camera, submits it to the existing renderer, and
    /// publishes the leased image with the exact exposure used to shade it.
    pub fn render_and_publish(
        &self,
        world: &mut World,
        renderer: &mut Renderer,
        main: &ExtractedView,
        generation: RenderFrameSourceGeneration,
        frame_index: u64,
    ) -> Result<(WgpuImageOutput, RenderReport), PlanarReflectionError> {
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
        let mut views = ExtractedViews::default();
        views.push(plan.view);
        let packet = build_image_render_frame_packet(generation, frame_index, &views, plan.target)?
            .ok_or(PlanarReflectionError::MissingPacket)?;
        let input = RenderInput::capture(world, packet);
        let (output, report) = renderer.render_to_image(world, &input)?;
        world
            .get_resource_or_init::<WaterPlanarReflections>()
            .publish_with_exposure(
                plan.target.image(),
                output.clone(),
                renderer.context(),
                plan.exposure_ev.exp2(),
            )?;
        Ok((output, report))
    }
}

#[derive(Clone)]
pub(super) struct PlanarReflection {
    pub(super) device: wgpu::Device,
    pub(super) output: WgpuImageOutput,
    pub(super) exposure: f32,
}

/// Leases for planar reflection targets rendered by a mirrored camera on the same renderer.
/// Publish its submitted output before rendering the water destination. When a target is missing
/// or its device is retired, the feature uses the camera environment and local reflection probes.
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
            return Err(WgpuRenderError::StaleSubmission);
        }
        self.0.insert(
            image,
            PlanarReflection {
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
        self.0.remove(&image).map(|reflection| reflection.output)
    }
}

pub(super) fn reflection_is_live(output: &WgpuImageOutput) -> bool {
    output.native_view().is_some()
        && output.producer().is_some_and(|producer| {
            matches!(
                producer.status(),
                GpuWorkStatus::Pending | GpuWorkStatus::Complete
            )
        })
}
