use nara_core::{Quat, Vec2};
use nara_ecs::Entity;
use nara_render_core::{
    RenderTarget, RenderViewId, ViewLoadOp, ViewportRect, viewport_physical_to_clip,
};

use nara_render_data::CameraProjection;

use super::*;

#[test]
fn settings_require_positive_finite_parameters() {
    let defaults = GtaoSettings::default();
    assert!(defaults.is_active());
    assert!(
        !GtaoSettings {
            enabled: false,
            ..defaults
        }
        .is_active()
    );
    for disabled in [0.0, -1.0, f32::INFINITY, f32::NAN] {
        assert!(
            !GtaoSettings {
                radius: disabled,
                ..defaults
            }
            .is_active()
        );
        assert!(
            !GtaoSettings {
                intensity: disabled,
                ..defaults
            }
            .is_active()
        );
    }
}

#[test]
fn reconstruction_uses_the_captured_projection_and_offset_viewport() {
    let viewport = ViewportRect::new(36, 21, 156, 104).unwrap();
    let rotation = Quat::from_rotation_y(0.42);
    let translation = Vec3::new(18.0, -5.0, 24.0);
    let world_from_camera = Mat4::from_rotation_translation(rotation, translation);
    let camera_point = Vec3::new(0.55, -0.32, -3.75);
    for projection in [
        CameraProjection::default(),
        CameraProjection::Perspective {
            fov_y: 1.1,
            near: 0.2,
            far: Some(24.0),
        },
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 4.0,
            near: 0.3,
            far: 12.0,
        },
    ] {
        let view = ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: Entity::PLACEHOLDER,
            target: RenderTarget::PrimaryWindow,
            viewport,
            mapping: projection
                .view_mapping(world_from_camera, viewport)
                .unwrap()
                .into(),
            order: 0,
            load: ViewLoadOp::Load,
        };
        let settings = GtaoSettings {
            half_resolution: false,
            enabled: true,
            radius: 1.8,
            intensity: 1.2,
        };
        let jitter = ViewJitter3d::sample(
            Some(nara_render_data_3d::TemporalJitter3d::default()),
            1,
            viewport,
        );
        let prev_origin = translation + Vec3::new(0.125, 0.5, -0.25);
        let uniform = GtaoView::for_reconstruction(
            &view,
            settings.radius,
            settings.intensity,
            jitter,
            prev_origin,
            None,
        )
        .unwrap();
        let far = Vec3::new(524288., -262144., 131072.);
        let moved = ExtractedView {
            mapping: projection
                .view_mapping(Mat4::from_rotation_translation(rotation, far), viewport)
                .unwrap()
                .into(),
            ..view
        };
        let distant = GtaoView::for_reconstruction(
            &moved,
            settings.radius,
            settings.intensity,
            jitter,
            far,
            None,
        )
        .unwrap();
        assert!(
            Mat4::from_cols_array_2d(&distant.clip_to_relative)
                .abs_diff_eq(Mat4::from_cols_array_2d(&uniform.clip_to_relative), 1e-5)
        );
        assert_eq!(uniform.viewport, [36, 21, 156, 104]);
        assert_eq!(uniform.orthographic_view_intensity[3], settings.intensity);
        assert_eq!(uniform.radius, settings.radius);

        let raster = view
            .world_to_viewport_3d(world_from_camera.transform_point3(camera_point))
            .unwrap();
        let ndc = viewport_physical_to_clip(viewport, Vec2::new(raster.x, raster.y)).unwrap();
        let clip = (ndc + jitter.current_ndc).extend(raster.z).extend(1.0);
        let relative = Mat4::from_cols_array_2d(&uniform.clip_to_relative) * clip;
        let orthographic_view = Vec3::from_slice(&uniform.orthographic_view_intensity);
        let from_anchor = match projection {
            CameraProjection::Perspective { .. } => {
                assert_eq!(orthographic_view, Vec3::ZERO);
                camera_point
            }
            CameraProjection::Orthographic { near, .. } => {
                assert!(orthographic_view.abs_diff_eq(rotation * Vec3::Z, 1e-5));
                camera_point + near * Vec3::Z
            }
        };
        let position = relative.truncate() / relative.w;
        assert!(position.abs_diff_eq(rotation * from_anchor, 1e-4));
        let history_position = position + Vec3::from_array(uniform.origin_delta);
        assert!(history_position.abs_diff_eq(
            world_from_camera.transform_point3(camera_point) - prev_origin,
            1e-4
        ));
    }
}

#[test]
fn shader_uniform_layout_matches_the_ring_upload() {
    let module = naga::front::wgsl::parse_str(GTAO()).unwrap();
    let uniform = module
        .global_variables
        .iter()
        .find_map(|(_, variable)| {
            (variable.space == naga::AddressSpace::Uniform).then_some(variable)
        })
        .unwrap();
    let naga::TypeInner::Struct { members, span } = &module.types[uniform.ty].inner else {
        panic!("GTAO view uniform must be a struct");
    };
    assert_eq!(*span as usize, size_of::<GtaoView>());
    assert!(members.iter().map(|member| member.offset as usize).eq([
        std::mem::offset_of!(GtaoView, clip_to_relative),
        std::mem::offset_of!(GtaoView, viewport),
        std::mem::offset_of!(GtaoView, orthographic_view_intensity),
        std::mem::offset_of!(GtaoView, radius),
        std::mem::offset_of!(GtaoView, half_resolution),
        std::mem::offset_of!(GtaoView, world_to_view_normal),
        std::mem::offset_of!(GtaoView, relative_to_prev),
        std::mem::offset_of!(GtaoView, prev_clip_to_relative),
        std::mem::offset_of!(GtaoView, ssil),
        std::mem::offset_of!(GtaoView, origin_delta),
        std::mem::offset_of!(GtaoView, bounce_limit),
    ]));

    let extent = Extent2d::new(168, 112).unwrap();
    let attachment = descriptor(extent);
    assert_eq!(attachment.format, wgpu::TextureFormat::Rgba16Float);
    assert_eq!(attachment.sample_count, 1);
    assert_eq!((attachment.size.width, attachment.size.height), (168, 112));
    assert!(
        attachment.usage.contains(
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT
        )
    );
}

#[test]
fn half_resolution_grid_is_view_local() {
    let target = Extent2d::new(640, 480).unwrap();
    let half = Some(GtaoSettings {
        half_resolution: true,
        ..Default::default()
    });
    let full = ViewportRect::from_extent(target).unwrap();
    assert_eq!(
        raw_extent(full, target, Some(GtaoSettings::default())),
        target
    );
    assert_eq!(
        raw_extent(full, target, half),
        Extent2d::new(320, 240).unwrap()
    );
    assert_eq!(
        raw_extent(ViewportRect::new(7, 9, 103, 109).unwrap(), target, half),
        Extent2d::new(52, 55).unwrap()
    );
}

#[test]
fn webgpu_core_gtao_ssil_and_history_layouts() {
    for entry in [
        "fs_gtao",
        "fs_gtao_blur",
        "fs_view_normal",
        "fs_opaque_history",
    ] {
        crate::assert_webgpu_core_layout(entry, &[&layout_entries(entry)]);
    }
}

#[test]
fn singular_ssil_history_disables_reprojection() {
    for previous in [
        Mat4::ZERO,
        Mat4::NAN,
        Mat4::from_scale(Vec3::new(1., 0., 1.)),
    ] {
        let mut view = GtaoView::zeroed();
        view.set_history(previous, SsilSettings::default());
        assert_eq!(view.ssil, [0.; 4]);
        assert!(Mat4::from_cols_array_2d(&view.prev_clip_to_relative).is_finite());
    }
}
