use nara_app::App;
use nara_asset::image::ImageAsset;
#[cfg(feature = "shader-reflect")]
use nara_asset::image::{ImageColorSpace, ImageExtent, ImageFormat};
use nara_core::{Color, Mat4, Vec3, ViewportRect};
#[cfg(feature = "shader-reflect")]
use nara_render_3d::MaterialBindingError;
use nara_render_3d::{RENDER_3D_CORE_PLUGIN_ID, prelude::*};
use nara_render_core::{RenderTarget, viewport_clip_to_physical};

#[test]
fn standalone_group_installs_the_core_and_keeps_explicit_settings() {
    let mut app = App::new();
    let shadows = ShadowConfig3d::for_quality_tier(RenderQualityTier::Medium)
        .with_softness(2.0)
        .with_cascade_overlap(0.25);
    app.insert_resource(shadows).unwrap();
    app.add_plugins(Render3dPlugins).unwrap();
    assert!(
        app.world()
            .resource::<nara_asset::AssetServer>()
            .loader_registry()
            .contains::<ImageAsset>()
    );
    assert!(app.has_plugin(RENDER_3D_CORE_PLUGIN_ID));
    assert!(app.has_plugin(nara_render_core::RENDER_PLUGIN_ID));
    assert_eq!(*app.world().resource::<ShadowConfig3d>(), shadows);
    assert_eq!(shadows.cascade_resolution, 768);
    assert_eq!(shadows.local_shadow_resolution, 384);
    assert_eq!(shadows.shadow_distance, 96.);
    assert_eq!(shadows.softness, 2.);
    assert_eq!(shadows.cascade_overlap, 0.25);
    let scaled = shadows
        .with_cascade_resolution(800)
        .with_local_shadow_resolution(400)
        .with_shadow_distance(80.)
        .with_quality_tier(RenderQualityTier::Ultra);
    assert_eq!(
        (
            scaled.cascade_resolution,
            scaled.local_shadow_resolution,
            scaled.shadow_distance
        ),
        (1600, 800, 120.)
    );
    assert_eq!(scaled.softness, shadows.softness);
}

#[test]
fn camera_projection_matches_offset_viewports_and_authored_aspect() {
    let viewport = ViewportRect::new(50, 20, 400, 200).unwrap();
    let pose = Mat4::from_translation(Vec3::new(10., 0., 0.));
    let camera = Camera {
        pipeline: nara_render_data::CameraPipeline::Pbr3d(nara_render_data::Pbr3dCameraConfig {
            aspect_ratio: Some(1.),
            msaa: MsaaSamples::X4,
            shading: CameraShading3d::Normals,
            ..Default::default()
        }),

        ..Camera::pbr_3d()
    }
    .with_target(RenderTarget::PrimaryWindow)
    .with_order(3)
    .with_viewport(viewport)
    .with_clear_color(Color::RED)
    .without_clear_color()
    .with_render_layers(RenderLayers::layer(2));
    assert_eq!(camera.pbr().unwrap().msaa, MsaaSamples::X4);
    assert_eq!(camera.pbr().unwrap().shading, CameraShading3d::Normals);
    assert_eq!(camera.clear_color, None);
    assert_eq!(camera.render_layers, RenderLayers::layer(2));
    assert!(camera.world_to_viewport(Vec3::Z, pose, viewport).is_none());
    assert!(
        camera
            .world_to_viewport(Vec3::NAN, pose, viewport)
            .is_none()
    );
    for projection in [
        CameraProjection::default(),
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 4.,
            near: 0.,
            far: 8.,
        },
    ] {
        let camera = camera.try_with_projection(projection).unwrap();
        let point = Vec3::new(11., 1., -4.);
        let clip = projection
            .view_mapping_for_aspect(pose, viewport, Some(1.))
            .unwrap()
            .project(point)
            .unwrap();
        let pixel = camera.world_to_viewport(point, pose, viewport).unwrap();
        assert_eq!(
            pixel,
            viewport_clip_to_physical(viewport, clip.truncate()).extend(clip.z)
        );
        let ray = camera
            .viewport_to_ray(pose, viewport, pixel.truncate())
            .unwrap();
        assert!(
            (point - ray.origin())
                .normalize()
                .abs_diff_eq(ray.direction(), 1e-5)
        );
    }
}

#[test]
#[cfg(feature = "shader-reflect")]
fn material_builders_preserve_binding_validation() {
    let shader = "
        struct MaterialParameters { tint: vec4f }
        @group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;
        @group(3) @binding(4) var image: texture_2d<f32>;
        fn lighting_custom(input: LightingCustomInput) -> vec3f {
            return textureLoad(image, vec2i(0), 0).rgb * material_parameters.tint.rgb;
        }";
    let pixel = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![255; 4],
    )
    .unwrap();
    let material = ShaderMaterial3d::from_wgsl(shader).unwrap();
    assert!(matches!(
        material.clone().with_uniform(&1u32),
        Err(MaterialBindingError::UniformSize {
            expected: 16,
            actual: 4
        })
    ));
    assert!(material.clone().with_texture(7, pixel.clone()).is_err());
    let bound = material
        .with_uniform(&[1.0f32; 4])
        .unwrap()
        .with_texture(4, pixel)
        .unwrap();
    bound.validate_resources().unwrap();
}

#[test]
fn viewport_builders_replace_and_clear_both_overrides() {
    let pixels = ViewportRect::new(8, 8, 16, 32).unwrap();
    let normalized = nara_render_core::NormalizedViewport::quadrant(1).unwrap();
    let first = Camera::pbr_3d()
        .with_viewport(pixels)
        .with_normalized_viewport(normalized);
    assert_eq!(
        (first.viewport, first.normalized_viewport),
        (None, Some(normalized))
    );
    let second = first.with_viewport(pixels);
    assert_eq!(
        (second.viewport, second.normalized_viewport),
        (Some(pixels), None)
    );
    for camera in [first, second] {
        let cleared = camera.without_viewport();
        assert_eq!(
            (cleared.viewport, cleared.normalized_viewport),
            (None, None)
        );
    }
}

#[test]
fn projection_rejects_invalid_pixels_but_extrapolates_beyond_finite_far() {
    let viewport = ViewportRect::new(0, 0, 800, 600).unwrap();
    for projection in [
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 2.,
            near: 0.,
            far: 10.,
        },
        CameraProjection::Perspective {
            fov_y: 1.,
            near: 0.1,
            far: Some(10.),
        },
    ] {
        let camera = Camera::pbr_3d().try_with_projection(projection).unwrap();
        let project = |point| camera.world_to_viewport(point, Mat4::IDENTITY, viewport);
        assert_eq!(project(Vec3::Z), None);
        assert_eq!(project(Vec3::new(1e37, 0., -1.)), None);
        assert!(project(Vec3::NEG_Z * 20.).unwrap().z < 0.);
        let mapping = camera.mapping_3d(Mat4::IDENTITY, viewport).unwrap();
        for empty in [
            ViewportRect {
                physical_width: 0,
                ..viewport
            },
            ViewportRect {
                physical_height: 0,
                ..viewport
            },
        ] {
            assert_eq!(
                nara_render_core::view::world_to_viewport_3d(mapping, empty, Vec3::NEG_Z),
                None
            );
        }
    }
}
