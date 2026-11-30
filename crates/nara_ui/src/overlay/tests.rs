use nara_core::{Color, Vec2};
use nara_ecs::Entity;
use nara_render_core::{Extent2d, ExtractedView, RenderViewId, ViewLoadOp, ViewMapping3d};

use super::*;

#[test]
fn single_sided_panel_faces_the_camera_even_when_its_center_is_behind_the_eye() {
    let projection =
        nara_core::camera::rh::proj::directx::perspective_infinite_reverse(1.0, 1.0, 0.1);
    let view = view(projection);
    let transform = Mat4::from_translation(Vec3::new(-0.5, 0.0, 0.25))
        * Mat4::from_rotation_y(std::f32::consts::FRAC_PI_4);
    assert!(
        view.world_to_viewport_3d(transform.w_axis.truncate())
            .is_none()
    );

    let ray = view.viewport_to_ray(Vec2::splat(50.0)).unwrap();
    let hit = panel(transform).intersect_world_ray(ray).unwrap();
    assert!(hit.front_facing);
    assert!(front_facing(projection, transform));

    let mirrored = transform * Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
    assert!(panel(mirrored).intersect_world_ray(ray).is_none());
    assert!(!front_facing(projection, mirrored));
}

#[test]
fn panel_facing_agrees_with_world_ray_under_orthographic_and_reflected_projections() {
    let projection =
        nara_core::camera::rh::proj::directx::orthographic(-1.0, 1.0, -1.0, 1.0, 10.0, 0.1);
    let transform = Mat4::from_translation(-2.0 * Vec3::Z);
    let mirrored = Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
    for projection in [projection, mirrored * projection] {
        let view = view(projection);
        let ray = view.viewport_to_ray(Vec2::splat(50.0)).unwrap();
        assert!(panel(transform).intersect_world_ray(ray).is_some());
        assert!(front_facing(projection, transform));
        assert!(
            panel(transform * mirrored)
                .intersect_world_ray(ray)
                .is_none()
        );
        assert!(!front_facing(projection, transform * mirrored));
    }
}

fn view(projection: Mat4) -> ExtractedView {
    ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target: RenderTarget::PrimaryWindow,
        viewport: ViewportRect::new(0, 0, 100, 100).unwrap(),
        mapping: ViewMapping3d::new(projection).unwrap().into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    }
}

fn panel(transform: Mat4) -> UiSurfaceMode {
    UiSurfaceMode::WorldSpace3d {
        transform,
        size_meters: Vec2::splat(2.0),
        resolution: Extent2d::new(100, 100).unwrap(),
        double_sided: false,
        depth_test: true,
    }
}
