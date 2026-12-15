use nara_app::App;
use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
use nara_core::{Color, Mat4, Vec3, ViewportRect};
use nara_render_3d::{MaterialBindingError, RENDER_3D_CORE_PLUGIN_ID, prelude::*};
use nara_render_core::{RenderTarget, viewport_clip_to_physical};

#[test]
fn standalone_group_installs_the_core_and_keeps_explicit_settings() {
    let mut app = App::new();
    let shadows = ShadowConfig3d::for_quality_tier(RenderQualityTier::Medium)
        .with_softness(2.0)
        .with_cascade_overlap(0.25);
    app.insert_resource(shadows).unwrap();
    app.add_plugins(Render3dPlugins).unwrap();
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
    let (camera, layers) = Camera3d {
        aspect_ratio: Some(1.),
        ..Default::default()
    }
    .with_target(RenderTarget::PrimaryWindow)
    .with_order(3)
    .with_viewport(viewport)
    .with_msaa(MsaaSamples::X4)
    .with_shading(CameraShading3d::Normals)
    .with_clear_color(Color::RED)
    .without_clear_color()
    .with_layers(RenderLayers::layer(2));
    assert_eq!(camera.msaa, MsaaSamples::X4);
    assert_eq!(camera.shading, CameraShading3d::Normals);
    assert_eq!(camera.clear_color, None);
    assert_eq!(layers, RenderLayers::layer(2));
    assert!(camera.world_to_viewport(Vec3::Z, pose, viewport).is_none());
    assert!(
        camera
            .world_to_viewport(Vec3::NAN, pose, viewport)
            .is_none()
    );
    for projection in [
        Projection3d::default(),
        Projection3d::Orthographic {
            viewport_height: 4.,
            near: 0.,
            far: 8.,
        },
    ] {
        let camera = camera.with_projection(projection);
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
    let material = Material3d::from_wgsl(shader).unwrap();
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
