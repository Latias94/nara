use std::collections::BTreeSet;

use nara::{
    core::{Color, Mat3, Mat4, Vec3},
    ecs::{Entity, Or, With, World},
    render_core::{ExtractedView, ExtractedViews, RenderImagePacket, RenderTarget, ViewDimension},
    render2d::Camera2d,
    render3d::{Camera3d, Projection3d},
    scene::{
        Name, SceneManager,
        components::{
            AmbientLight, Camera2dSource, Camera3dSource, DirectionalLight, PointLight, SpotLight,
        },
        spatial::{InheritedVisibility, Transform2d, Transform3d},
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
            if dimension == ViewDimension::TwoD {
                if let Some(mut source) = world.get_mut::<Camera2dSource>(entity) {
                    source.active = true;
                }
                if let Some(mut camera) = world.get_mut::<Camera2d>(entity) {
                    camera.enabled = true;
                }
            } else {
                if let Some(mut source) = world.get_mut::<Camera3dSource>(entity) {
                    source.enabled = true;
                }
                if let Some(mut camera) = world.get_mut::<Camera3d>(entity) {
                    camera.enabled = true;
                }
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
    let mut cameras = world.query_filtered::<Entity, Or<(
        With<Camera2dSource>,
        With<Camera2d>,
        With<Camera3dSource>,
        With<Camera3d>,
    )>>();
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
    let dimension = if world.get::<Camera3d>(entity).is_some()
        || world.get::<Camera3dSource>(entity).is_some()
    {
        ViewDimension::ThreeD
    } else {
        ViewDimension::TwoD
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
                Transform3d::from_translation(eye)
                    .try_looking_at(aim, Vec3::Y)
                    .or_else(|| Transform3d::from_translation(eye).try_looking_at(aim, Vec3::X))
                    .ok_or("invalid 3D camera pose")?,
                Camera3d {
                    target,
                    projection: Projection3d::Perspective {
                        fov_y: fov_deg.to_radians(),
                        near: 0.1,
                        far: None,
                    },
                    ..Camera3d::default()
                },
            ))
            .id(),
        CameraOverride::TwoD { center, zoom } => world
            .spawn((
                Transform2d::from_translation(center),
                Camera2d {
                    target,
                    viewport_height: viewport_height(height, zoom)?,
                    ..Camera2d::default()
                },
            ))
            .id(),
    })
}

pub fn route(world: &mut World, bindings: &[CameraBinding]) {
    let mut cameras_2d = world.query::<(
        Entity,
        &mut Camera2d,
        Option<&Camera2dSource>,
        &InheritedVisibility,
    )>();
    let mut cameras_3d = world.query::<(Entity, &mut Camera3d, &InheritedVisibility)>();
    let automatic = bindings.iter().find(|binding| binding.explicit.is_none());
    let mut first = None;
    for (entity, mut camera, source, visibility) in cameras_2d.iter_mut(world) {
        if let Some(binding) = bindings
            .iter()
            .find(|binding| binding.explicit == Some((entity, ViewDimension::TwoD)))
        {
            camera.target = binding.target;
            camera.enabled = true;
        } else if bindings
            .iter()
            .any(|binding| binding.target == camera.target)
        {
            camera.target = RenderTarget::PrimaryWindow;
        }
        if automatic.is_some()
            && visibility.get()
            && camera.enabled
            && source.is_none_or(|source| source.active)
        {
            consider(&mut first, camera.order, entity, false);
        }
    }
    for (entity, mut camera, visibility) in cameras_3d.iter_mut(world) {
        if let Some(binding) = bindings
            .iter()
            .find(|binding| binding.explicit == Some((entity, ViewDimension::ThreeD)))
        {
            camera.target = binding.target;
            camera.enabled = true;
        } else if bindings
            .iter()
            .any(|binding| binding.target == camera.target)
        {
            camera.target = RenderTarget::PrimaryWindow;
        }
        if automatic.is_some() && visibility.get() && camera.enabled {
            consider(&mut first, camera.order, entity, true);
        }
    }
    if let Some((binding, (_, entity, is_3d))) = automatic.zip(first) {
        if is_3d {
            if let Some(mut camera) = world.get_mut::<Camera3d>(entity) {
                camera.target = binding.target;
            }
        } else if let Some(mut camera) = world.get_mut::<Camera2d>(entity) {
            camera.target = binding.target;
        }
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
    let angle = Transform3d::from_translation(Vec3::ZERO)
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

pub fn describe(
    world: &World,
    view: &ExtractedView,
    explicit: Option<CameraOverride>,
) -> Option<CaptureCamera> {
    let entity = view.camera_entity;
    let scene_entity = world.resource::<SceneManager>().address_of(world, entity);
    let extent = view.viewport.extent();
    let pose = if let Some(mapping) = view.mapping_2d() {
        let camera = world.get::<Camera2d>(entity)?;
        let viewport_height = camera.viewport_height / camera.zoom;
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
        let camera = world.get::<Camera3d>(entity)?;
        let position = mapping.camera_world_position()?;
        let mut transform = Mat4::from_mat3(mapping.world_to_view_normal_matrix()?.transpose());
        transform.w_axis = position.extend(1.0);
        let forward = -transform.z_axis.truncate().normalize_or_zero();
        let target = match explicit {
            Some(CameraOverride::ThreeD { target, .. }) => target,
            _ => position + forward,
        };
        let projection = match camera.projection {
            Projection3d::Perspective { fov_y, near, far } => CaptureProjection::Perspective {
                fov_deg: fov_y.to_degrees(),
                near,
                far,
            },
            Projection3d::Orthographic {
                viewport_height,
                near,
                far,
            } => CaptureProjection::Orthographic {
                viewport_height,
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
            clip_from_camera: (world_to_clip * transform).to_cols_array(),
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
        core::Mat4,
        ecs::bevy_ecs::schedule::Schedule,
        render_core::{RenderViewId, ViewportRect},
        scene::spatial::{ChildOf, Visibility, propagate_spatial_3d, register_spatial_3d},
    };

    #[test]
    fn dual_camera_reports_the_extracted_view_dimension() {
        let mut world = World::new();
        world.init_resource::<SceneManager>();
        let camera = Camera3d::default();
        let entity = world
            .spawn((
                camera,
                Camera2d::default(),
                Transform2d::default(),
                Transform3d::default(),
            ))
            .id();
        let viewport = ViewportRect::new(0, 0, 1280, 720).unwrap();
        let view = ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            entity,
            RenderTarget::PrimaryWindow,
            viewport,
            camera
                .projection
                .view_mapping(Mat4::IDENTITY, viewport)
                .unwrap(),
            0,
            None,
        );
        assert!(matches!(
            describe(&world, &view, None).unwrap().pose,
            CaptureCameraPose::ThreeD { .. }
        ));
    }

    #[test]
    fn only_visible_lights_with_positive_intensity_and_color_suppress_preview_lighting() {
        let mut world = World::new();
        register_spatial_3d(&mut world);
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
        propagate.add_systems(propagate_spatial_3d);
        propagate.run(&mut world);
        assert!(!has_effective_light(&mut world));
        world.entity_mut(parent).insert(Visibility::Visible);
        propagate.run(&mut world);
        assert!(has_effective_light(&mut world));
    }
}
