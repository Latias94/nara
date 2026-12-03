use nara::{
    core::{Color, Vec3},
    ecs::{Entity, World},
    render_core::{ExtractedView, ExtractedViews, RenderTarget, ViewDimension},
    render2d::Camera2d,
    render3d::{Camera3d, Projection3d},
    scene::{
        SceneManager,
        components::{AmbientLight, Camera2dSource, DirectionalLight, PointLight, SpotLight},
        spatial::{
            GlobalTransform2d, GlobalTransform3d, InheritedVisibility, Transform2d, Transform3d,
        },
    },
};
use serde_json::{Value, json};

use nara::core::visual_verification::{CameraOverride, viewport_height};

pub fn spawn_override(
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
                Transform3d::looking_at(eye, aim, Vec3::Y)
                    .or_else(|| Transform3d::looking_at(eye, aim, Vec3::X))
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

pub fn route(world: &mut World, target: RenderTarget, explicit: Option<Entity>) {
    let mut cameras_2d = world.query::<(
        Entity,
        &mut Camera2d,
        Option<&Camera2dSource>,
        &InheritedVisibility,
    )>();
    let mut cameras_3d = world.query::<(Entity, &mut Camera3d, &InheritedVisibility)>();
    let mut candidates = Vec::new();
    for (entity, mut camera, source, visibility) in cameras_2d.iter_mut(world) {
        if camera.target == target && Some(entity) != explicit {
            camera.target = RenderTarget::PrimaryWindow;
        }
        if explicit.is_none() && visibility.get() && source.is_none_or(|source| source.active) {
            candidates.push((camera.order, entity, false));
        }
    }
    for (entity, mut camera, visibility) in cameras_3d.iter_mut(world) {
        if camera.target == target && Some(entity) != explicit {
            camera.target = RenderTarget::PrimaryWindow;
        }
        if explicit.is_none() && visibility.get() && camera.enabled {
            candidates.push((camera.order, entity, true));
        }
    }
    if let Some((_, entity, is_3d)) = candidates
        .into_iter()
        .min_by_key(|(order, entity, dimension)| (*order, *dimension, entity.index()))
    {
        if is_3d {
            if let Some(mut camera) = world.get_mut::<Camera3d>(entity) {
                camera.target = target;
            }
        } else if let Some(mut camera) = world.get_mut::<Camera2d>(entity) {
            camera.target = target;
        }
    }
}

pub fn apply_default_light(world: &mut World, target: RenderTarget) -> bool {
    let is_3d = world
        .resource::<ExtractedViews>()
        .as_slice()
        .iter()
        .any(|view| view.target == target && view.dimension() == ViewDimension::ThreeD);
    if !is_3d || has_effective_light(world) {
        return false;
    }
    let angle = Transform3d::looking_at(Vec3::ZERO, Vec3::new(-0.5, -1.0, -0.4), Vec3::Y)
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
) -> Option<Value> {
    let entity = view.camera_entity;
    let scene_entity = world.resource::<SceneManager>().address_of(world, entity);
    let extent = view.viewport.extent();
    let mut report = if view.dimension() == ViewDimension::TwoD {
        let camera = world.get::<Camera2d>(entity)?;
        let pose = world.get::<GlobalTransform2d>(entity)?;
        let zoom = match explicit {
            Some(CameraOverride::TwoD { zoom, .. }) => zoom,
            _ => extent.height as f32 / camera.viewport_height,
        };
        json!({
            "dimension": "2d", "center": pose.translation().to_array(), "zoom": zoom,
            "viewport_height": camera.viewport_height, "world_from_camera": pose.matrix().to_cols_array(),
        })
    } else {
        let camera = world.get::<Camera3d>(entity)?;
        let pose = world.get::<GlobalTransform3d>(entity)?;
        let transform = pose.matrix();
        let position = pose.translation();
        let forward = -transform.z_axis.truncate().normalize_or_zero();
        let target = match explicit {
            Some(CameraOverride::ThreeD { target, .. }) => target,
            _ => position + forward,
        };
        let projection = match camera.projection {
            Projection3d::Perspective { fov_y, near, far } => {
                json!({"kind": "perspective", "fov_deg": fov_y.to_degrees(), "near": near, "far": far})
            }
            Projection3d::Orthographic {
                viewport_height,
                near,
                far,
            } => {
                json!({"kind": "orthographic", "viewport_height": viewport_height, "near": near, "far": far})
            }
        };
        json!({
            "dimension": "3d", "eye": position.to_array(), "target": target.to_array(),
            "forward": forward.to_array(), "world_from_camera": transform.to_cols_array(),
            "projection": projection, "aspect_ratio": camera.aspect_ratio.unwrap_or(extent.width as f32 / extent.height as f32),
            "msaa": format!("{:?}", camera.msaa),
        })
    };
    report["source"] = json!(if explicit.is_some() {
        "override"
    } else {
        "authored"
    });
    report["entity_id"] = json!(scene_entity.map(|address| address.entity.to_string()));
    report["order"] = json!(view.order);
    Some(report)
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
        assert_eq!(describe(&world, &view, None).unwrap()["dimension"], "3d");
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
