use std::collections::BTreeSet;

use nara::{
    core::{Color, Mat3, Vec3},
    ecs::{Entity, Or, With, World},
    render_core::{ExtractedView, ExtractedViews, RenderImagePacket, RenderTarget, ViewDimension},
    render3d::{
        Camera, CameraPipeline, CameraProjection, Pbr3dCameraConfig, PbrViewPose, PbrViewPoses,
    },
    scene::{
        Name, SceneManager,
        components::{
            AmbientLight, CameraKind, CameraSource, DirectionalLight, PointLight, SpotLight,
        },
        spatial::{InheritedVisibility, Transform},
    },
};
use nara_dev_protocol::visual_verification::{
    CameraOverride, CameraTarget, CaptureSettings, viewport_height,
};

use crate::wire::{
    CaptureCamera, CaptureCameraPose, CaptureCameraSource, CaptureProjection, CaptureViewport,
};

#[derive(Clone, Copy)]
pub struct CameraBinding {
    pub target: RenderTarget,
    pub override_pose: Option<CameraOverride>,
    explicit: Option<(Entity, ViewDimension)>,
}

pub fn bind(
    world: &mut World,
    images: &[RenderImagePacket],
    settings: &CaptureSettings,
) -> Result<Vec<CameraBinding>, String> {
    let mut used = BTreeSet::new();
    let mut bindings = Vec::with_capacity(images.len());
    for (index, image) in images.iter().enumerate() {
        let target = RenderTarget::Image(image.image());
        let selector = settings.cameras.get(index);
        let override_pose = match selector {
            Some(CameraTarget::Override(pose)) => Some(*pose),
            _ => settings.camera,
        };
        let explicit = if let Some(pose) = override_pose {
            let entity = spawn_override(world, pose, target, settings.height)?;
            let dimension = match pose {
                CameraOverride::TwoD { .. } => ViewDimension::TwoD,
                CameraOverride::ThreeD { .. } => ViewDimension::ThreeD,
            };
            Some((entity, dimension))
        } else if let Some(selector) = selector {
            let (entity, dimension) = find_authored(world, selector)?;
            if !used.insert(entity) {
                return Err("the same authored camera was selected more than once".into());
            }
            if let Some(mut source) = world.get_mut::<CameraSource>(entity) {
                source.enabled = true;
            }
            if let Some(mut camera) = world.get_mut::<Camera>(entity) {
                camera.enabled = true;
                camera.target = target;
            }
            Some((entity, dimension))
        } else {
            None
        };
        bindings.push(CameraBinding {
            target,
            override_pose,
            explicit,
        });
    }
    Ok(bindings)
}

fn find_authored(
    world: &mut World,
    selector: &CameraTarget,
) -> Result<(Entity, ViewDimension), String> {
    let mut cameras = world.query_filtered::<Entity, Or<(With<CameraSource>, With<Camera>)>>();
    let manager = world.resource::<SceneManager>();
    let mut matches = cameras.iter(world).filter(|&entity| match selector {
        CameraTarget::Uuid(uuid) => manager
            .address_of(world, entity)
            .is_some_and(|address| address.entity == *uuid),
        CameraTarget::Name(name) => world
            .get::<Name>(entity)
            .is_some_and(|value| value.0 == *name),
        CameraTarget::Override(_) => false,
    });
    let selector = selector.argument();
    let entity = matches
        .next()
        .ok_or_else(|| format!("no camera matches {selector:?}"))?;
    if matches.next().is_some() {
        return Err(format!(
            "camera selector {selector:?} is ambiguous. Select by UUID"
        ));
    }
    let live = world.get::<Camera>(entity).map(Camera::kind);
    let source = world.get::<CameraSource>(entity).map(|c| c.pipeline);
    if live.zip(source).is_some_and(|(a, b)| a != b) {
        return Err(format!(
            "camera {selector:?} has conflicting source and live pipelines"
        ));
    }
    let dimension = match live.or(source).ok_or("missing camera pipeline")? {
        CameraKind::Flat2d => ViewDimension::TwoD,
        CameraKind::Pbr3d => ViewDimension::ThreeD,
    };
    Ok((entity, dimension))
}

fn spawn_override(
    world: &mut World,
    camera: CameraOverride,
    target: RenderTarget,
    height: u32,
) -> Result<Entity, String> {
    Ok(match camera {
        CameraOverride::ThreeD {
            eye,
            target: aim,
            fov_deg,
        } => world
            .spawn((
                Transform::from_translation(eye)
                    .try_looking_at(aim, Vec3::Y)
                    .or_else(|| Transform::from_translation(eye).try_looking_at(aim, Vec3::X))
                    .ok_or("invalid 3D camera pose")?,
                Camera {
                    target,
                    projection: CameraProjection::Perspective {
                        fov_y: fov_deg.to_radians(),
                        near: 0.1,
                        far: None,
                    },
                    ..Camera::pbr_3d()
                },
            ))
            .id(),
        CameraOverride::TwoD { center, zoom } => world
            .spawn((
                Transform::from_translation(center.extend(0.0)),
                Camera {
                    target,
                    projection: CameraProjection::Orthographic {
                        height: viewport_height(height, zoom)?,
                        zoom: 1.,
                        near: 0.1,
                        far: 1000.,
                    },
                    ..Camera::flat_2d()
                },
            ))
            .id(),
    })
}

pub fn route(world: &mut World, bindings: &[CameraBinding]) {
    let automatic = bindings.iter().find(|b| b.explicit.is_none());
    let mut first = None;
    let mut cameras = world.query::<(
        Entity,
        &mut Camera,
        Option<&CameraSource>,
        &InheritedVisibility,
    )>();
    for (entity, mut camera, source, visibility) in cameras.iter_mut(world) {
        let dimension = match camera.pipeline {
            CameraPipeline::Flat2d(_) => ViewDimension::TwoD,
            CameraPipeline::Pbr3d(_) => ViewDimension::ThreeD,
        };
        if let Some(binding) = bindings
            .iter()
            .find(|b| b.explicit == Some((entity, dimension)))
        {
            camera.target = binding.target;
            camera.enabled = true;
            continue;
        }
        if bindings.iter().any(|b| b.target == camera.target) {
            camera.target = RenderTarget::PrimaryWindow;
        }
        if automatic.is_some()
            && visibility.get()
            && camera.enabled
            && source.is_none_or(|s| s.enabled && s.pipeline == camera.kind())
        {
            consider(
                &mut first,
                camera.order,
                entity,
                dimension == ViewDimension::ThreeD,
            );
        }
    }
    if let Some((binding, (_, entity, _))) = automatic.zip(first) {
        world.get_mut::<Camera>(entity).unwrap().target = binding.target;
    }
}

fn consider(first: &mut Option<(i32, Entity, bool)>, order: i32, entity: Entity, is_3d: bool) {
    if first.is_none_or(|(old_order, old_entity, old_3d)| {
        (order, is_3d, entity.index()) < (old_order, old_3d, old_entity.index())
    }) {
        *first = Some((order, entity, is_3d));
    }
}

pub fn apply_default_light(world: &mut World, bindings: &[CameraBinding]) -> bool {
    let is_3d = world
        .resource::<ExtractedViews>()
        .as_slice()
        .iter()
        .any(|view| {
            view.dimension() == ViewDimension::ThreeD
                && bindings.iter().any(|binding| binding.target == view.target)
        });
    if !is_3d || has_effective_light(world) {
        return false;
    }
    let angle = Transform::from_translation(Vec3::ZERO)
        .try_looking_at(Vec3::new(-0.5, -1.0, -0.4), Vec3::Y)
        .unwrap_or_default();
    world.spawn((
        angle,
        DirectionalLight {
            intensity: 2.0,
            ..DirectionalLight::default()
        },
    ));
    world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 0.25,
    });
    true
}

fn has_effective_light(world: &mut World) -> bool {
    let mut lights = world.query::<(
        &InheritedVisibility,
        Option<&DirectionalLight>,
        Option<&AmbientLight>,
        Option<&PointLight>,
        Option<&SpotLight>,
    )>();
    lights
        .iter(world)
        .any(|(visible, directional, ambient, point, spot)| {
            visible.get()
                && [
                    directional.map(|light| (light.intensity, light.color)),
                    ambient.map(|light| (light.intensity, light.color)),
                    point.map(|light| (light.intensity, light.color)),
                    spot.map(|light| (light.intensity, light.color)),
                ]
                .into_iter()
                .flatten()
                .any(|(intensity, color)| {
                    let rgb = [color.r, color.g, color.b];
                    intensity.is_finite()
                        && intensity > 0.0
                        && rgb.iter().all(|channel| channel.is_finite())
                        && rgb.iter().any(|&channel| channel > 0.0)
                })
        })
}

/// Geometry and pipeline state from the extraction passed to the renderer.
#[derive(Clone, Copy)]
pub struct PbrShot {
    pub config: Pbr3dCameraConfig,
    pose: PbrViewPose,
}

impl PbrShot {
    pub fn freeze(world: &World, view: &ExtractedView) -> Option<Self> {
        view.mapping_3d()?;
        Some(Self {
            config: *world.get::<Camera>(view.camera_entity)?.pbr()?,
            pose: *world.get_resource::<PbrViewPoses>()?.0.get(&view.id)?,
        })
    }
}

pub fn describe(
    world: &World,
    view: &ExtractedView,
    frozen: Option<&PbrShot>,
    explicit: Option<CameraOverride>,
) -> Option<CaptureCamera> {
    let entity = view.camera_entity;
    let scene_entity = world.resource::<SceneManager>().address_of(world, entity);
    let extent = view.viewport.extent();
    let pose = if let Some(mapping) = view.mapping_2d() {
        // The submitted mapping already includes framing, zoom, snapping and shake.
        let viewport_height = 2.0 * mapping.clip_to_world_matrix().y_axis.truncate().length();
        let half =
            nara::render_core::view::orthographic_half_extents(viewport_height, view.viewport)?;
        let world_from_camera = mapping.clip_to_world_matrix() * Mat3::from_scale(half.recip());
        CaptureCameraPose::TwoD {
            center: mapping.clip_to_world(nara::core::Vec2::ZERO).to_array(),
            zoom: extent.height as f32 / viewport_height,
            viewport_height,
            world_from_camera: [
                world_from_camera.x_axis.x,
                world_from_camera.x_axis.y,
                world_from_camera.y_axis.x,
                world_from_camera.y_axis.y,
                world_from_camera.z_axis.x,
                world_from_camera.z_axis.y,
            ],
            world_to_clip: mapping.world_to_clip_matrix().to_cols_array(),
        }
    } else {
        let mapping = view.mapping_3d()?;
        let PbrShot {
            config: camera,
            pose: shot,
        } = frozen?;
        let transform = shot.world_from_camera;
        let position = transform.w_axis.truncate();
        let forward = -transform.z_axis.truncate().normalize_or_zero();
        let target = match explicit {
            Some(CameraOverride::ThreeD { target, .. }) => target,
            _ => position + forward,
        };
        let projection = match shot.projection {
            CameraProjection::Perspective { fov_y, near, far } => CaptureProjection::Perspective {
                fov_deg: fov_y.to_degrees(),
                near,
                far,
            },
            CameraProjection::Orthographic {
                height,
                zoom,
                near,
                far,
            } => CaptureProjection::Orthographic {
                viewport_height: height / zoom,
                near,
                far,
            },
        };
        let world_to_clip = mapping.world_to_clip_matrix();
        CaptureCameraPose::ThreeD {
            eye: position.to_array(),
            target: target.to_array(),
            forward: forward.to_array(),
            world_from_camera: transform.to_cols_array(),
            world_to_clip: world_to_clip.to_cols_array(),
            clip_from_camera: mapping.view_to_clip_matrix()?.to_cols_array(),
            projection,
            aspect_ratio: camera
                .aspect_ratio
                .unwrap_or(extent.width as f32 / extent.height as f32),
            msaa: format!("{:?}", camera.msaa),
        }
    };
    Some(CaptureCamera {
        source: if explicit.is_some() {
            CaptureCameraSource::Override
        } else {
            CaptureCameraSource::Authored
        },
        entity_id: scene_entity.map(|address| address.entity.to_string()),
        order: view.order,
        viewport: CaptureViewport {
            x: view.viewport.physical_x,
            y: view.viewport.physical_y,
            width: extent.width,
            height: extent.height,
        },
        pose,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara::{
        ecs::bevy_ecs::schedule::Schedule,
        render_core::{Extent2d, RenderImage2d},
        scene::spatial::{ChildOf, Visibility, propagate_spatial, register_spatial},
    };

    #[test]
    fn same_order_prefers_flat_and_two_selections_route_to_distinct_images() {
        let mut world = World::new();
        world.init_resource::<SceneManager>();
        register_spatial(&mut world);
        let pbr = world.spawn((Name("Pbr".into()), Camera::pbr_3d())).id();
        let flat = world.spawn((Name("Flat".into()), Camera::flat_2d())).id();
        let mut schedule = Schedule::default();
        schedule.add_systems(propagate_spatial);
        schedule.run(&mut world);
        let images = [0, 1].map(|_| {
            RenderImagePacket::new(
                RenderImage2d::allocate_handle().unwrap(),
                Extent2d::new(1280, 720).unwrap(),
            )
            .unwrap()
        });
        let mut settings = CaptureSettings::default();
        let auto = bind(&mut world, &images[..1], &settings).unwrap();
        route(&mut world, &auto);
        assert_eq!(world.get::<Camera>(flat).unwrap().target, auto[0].target);
        settings.cameras = ["Pbr", "Flat"]
            .map(|name| CameraTarget::Name(name.into()))
            .to_vec();
        let bindings = bind(&mut world, &images, &settings).unwrap();
        route(&mut world, &bindings);
        for (index, entity) in [pbr, flat].into_iter().enumerate() {
            assert_eq!(
                world.get::<Camera>(entity).unwrap().target,
                RenderTarget::Image(images[index].image())
            );
        }
        settings.cameras[1] = settings.cameras[0].clone();
        assert!(bind(&mut world, &images, &settings).is_err());
        world.entity_mut(pbr).insert(CameraSource::flat_2d());
        assert!(
            find_authored(&mut world, &settings.cameras[0])
                .unwrap_err()
                .contains("conflicting")
        );
        world.spawn((Name("Pbr".into()), Camera::pbr_3d()));
        assert!(
            find_authored(&mut world, &settings.cameras[0])
                .unwrap_err()
                .contains("ambiguous")
        );
    }

    #[test]
    fn only_visible_lights_with_positive_intensity_and_color_suppress_preview_lighting() {
        let mut world = World::new();
        register_spatial(&mut world);
        let parent = world.spawn(Visibility::Hidden).id();
        world.spawn((PointLight::default(), ChildOf(parent)));
        world.spawn(AmbientLight {
            color: Color::BLACK,
            intensity: 1.0,
        });
        world.spawn(DirectionalLight {
            intensity: f32::INFINITY,
            ..Default::default()
        });
        let mut propagate = Schedule::default();
        propagate.add_systems(propagate_spatial);
        propagate.run(&mut world);
        assert!(!has_effective_light(&mut world));
        world.entity_mut(parent).insert(Visibility::Visible);
        propagate.run(&mut world);
        assert!(has_effective_light(&mut world));
    }
}
