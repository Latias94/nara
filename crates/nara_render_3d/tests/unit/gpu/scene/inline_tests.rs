use nara_asset::model::VertexSkin;
use nara_core::ViewMapping3d;
use nara_scene::spatial::InheritedVisibility;

use super::*;
use nara_render_data_3d::skinning::{SkinWinding, skin_joint_range};

#[test]
fn visibility_envelope_covers_minimum_render_scale_without_changing_projection() {
    use nara_render_core::ViewportRect;
    let viewport = ViewportRect::new(0, 0, 641, 361).unwrap();
    let view = ViewGeometry::new(ViewMapping3d::new(Mat4::IDENTITY).unwrap()).unwrap();
    let cull =
        crate::gpu::batch::RelativeViewCull::new(view, viewport, Some(Vec3::ZERO), None).unwrap();
    assert_eq!(cull.clip, Mat4::IDENTITY);
    for sign in [-1., 1.] {
        let point = Vec3::new(sign * (1. + 1. / 161.), sign * (1. + 1. / 91.), 0.5);
        let p = cull.visibility_clip.project_point3(point);
        assert!(p.x.abs() <= 1. && p.y.abs() <= 1.);
        assert!(cull.visibility_clip.project_point3(point * 1.02).x.abs() > 1.);
    }
}

#[test]
fn admitted_spatial_fallback_overrides_native_x4() {
    use nara_render_core::{
        ViewResolution, ViewportRect,
        gpu::{ReconstructionMode, ResolvedViewPlan},
    };
    let display = ViewportRect::new(0, 0, 320, 180).unwrap();
    let mut plan =
        ResolvedViewPlan::native(ViewResolution::native(display, display.extent()).unwrap());
    assert_eq!(admitted_samples(&plan, MsaaSamples::X4), 4);
    plan.reconstruction = ReconstructionMode::Spatial;
    assert_eq!(admitted_samples(&plan, MsaaSamples::X4), 1);
    plan.sample_count = 4;
    assert_eq!(admitted_samples(&plan, MsaaSamples::Off), 4);
}

#[test]
fn orthographic_post_projection_measures_depth_from_the_camera_origin() {
    let viewport = nara_render_core::ViewportRect::new(0, 0, 120, 80).unwrap();
    let projection = crate::CameraProjection::Orthographic {
        zoom: 1.0,
        height: 5.0,
        near: 3.0,
        far: 60.0,
    }
    .projection_matrix(viewport)
    .unwrap();
    let origin = Vec3::new(2.0, 4.0, 8.0);
    let world_to_clip = projection * Mat4::from_translation(-origin);
    let camera = ViewGeometry::new(ViewMapping3d::new(world_to_clip).unwrap()).unwrap();
    let settings = ViewSettings {
        camera_position: Some(origin),
        ..view_settings()
    };
    let point = Vec3::new(0.0, 0.0, -7.0);
    let clip = world_to_clip.project_point3(origin + point);
    let reconstructed = post_projection(camera, Some(&settings))
        .inverse()
        .project_point3(clip);
    assert!(reconstructed.abs_diff_eq(point, 1.0e-4));
}

#[test]
fn skin_winding_accounts_for_mixed_and_missing_influences() {
    let reflected = Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
    let singular = Mat4::from_scale(Vec3::new(0.0, 1.0, 1.0));
    let vertex = |joint| VertexSkin {
        joints: [joint, u16::MAX, 0, 0],
        weights: [1.0, 0.0, 0.0, 0.0],
    };
    let classify = |palette: &[Mat4], skin: &[VertexSkin]| {
        SkinWinding::from_palette(palette, || skin_joint_range(skin))
    };
    let skin = [vertex(0), vertex(1)];
    assert_eq!(classify(&[], &skin), SkinWinding::Positive);
    assert_eq!(
        SkinWinding::from_palette(&[Mat4::IDENTITY, Mat4::IDENTITY], || {
            panic!("positive palettes do not need mesh skin metadata")
        }),
        SkinWinding::Positive
    );
    assert_eq!(
        classify(&[reflected], &[vertex(0)]),
        SkinWinding::UniformReflection(0)
    );
    assert_eq!(
        classify(&[Mat4::IDENTITY, reflected], &[vertex(1)]),
        SkinWinding::UniformReflection(1)
    );
    assert_eq!(
        classify(&[reflected, reflected], &skin),
        SkinWinding::UniformReflection(0)
    );
    for palette in [
        &[reflected, Mat4::IDENTITY][..],
        &[reflected, singular],
        &[reflected, Mat4::from_translation(Vec3::X) * reflected],
        &[reflected],
    ] {
        assert_eq!(classify(palette, &skin), SkinWinding::Uncertain);
    }
    assert_eq!(classify(&[reflected], &[vertex(1)]), SkinWinding::Positive);
}

#[test]
fn negative_joints_can_blend_into_positive_winding() {
    use std::sync::Arc;

    use nara_asset::model::{MeshAsset, MeshAttributes};

    use crate::{Mesh3d, SkinnedMesh};

    let a = Mat4::from_scale(Vec3::new(-2.0, 1.0, 1.0));
    let b = Mat4::from_scale(Vec3::new(1.0, -2.0, 1.0));
    let blend = (a + b) * 0.5;
    assert!(a.determinant() < 0.0 && b.determinant() < 0.0);
    assert!(blend.determinant() > 0.0);
    let triangle_normal = blend
        .transform_vector3(Vec3::X)
        .cross(blend.transform_vector3(Vec3::Y));
    assert!(triangle_normal.z > 0.0);

    let mesh = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes {
            skin: Some(vec![
                VertexSkin {
                    joints: [0, 1, 0, 0],
                    weights: [0.5, 0.5, 0.0, 0.0],
                };
                3
            ]),
            ..Default::default()
        },
    )
    .unwrap();
    let mut world = World::new();
    world.spawn((
        Mesh3d::from_mesh(Arc::new(mesh)),
        SkinnedMesh::new(vec![a, b]).unwrap(),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let mut scene = SceneWorld::default();
    scene.instances.sync(&world, &LodViews::default());

    assert!(scene.instances.draws[0].double_sided);
    assert!(!scene.instances.draws[0].reflected);
    assert_eq!(scene.instances.data[0].skin_count, 2);
}

fn view_settings() -> ViewSettings {
    ViewSettings {
        shadows: Default::default(),
        portals: false,
        samples: MsaaSamples::Off,
        shading: CameraShading3d::Lit,
        background: None,
        camera_position: None,
        camera_origin_exempt: false,
        gtao: None,
        ssil: None,
        visibility: ViewVisibility::default(),
        cut: None,
        lighting_cut: None,
        jitter: None,
        motion_vectors: false,
        taa: false,
        ssr: false,
        ssr_with_msaa: false,
        outline: Default::default(),
        auto_exposure: None,
        fog: None,
        exposure: 0.0,
        environment: EnvironmentSettings3d::default(),
    }
}

#[test]
fn jitter_respects_taa_demand_before_visibility_and_upload() {
    let mut settings = view_settings();
    assert!(settings.effective_jitter().is_none());
    for taa_only in [false, true] {
        settings.jitter = Some(crate::TemporalJitter3d {
            taa_only,
            ..Default::default()
        });
        for taa in [false, true] {
            settings.taa = taa;
            assert_eq!(settings.effective_jitter().is_some(), !taa_only || taa);
        }
    }
}

#[test]
fn view_fallbacks_only_require_active_attachments() {
    let full = ViewSupport {
        limits: nara_render_core::gpu::device_capability_limits(
            &wgpu::Limits::default(),
            wgpu::DownlevelFlags::all(),
            wgpu::Features::empty(),
        ),
        bindless: None,
        msaa_scene: true,
        msaa_velocity: true,
        msaa_outline: true,
        transient_saves_memory: false,
        storage_compute: true,
        ..Default::default()
    };
    for (support, motion, outline, expected) in [
        (full, true, true, MsaaSamples::X4),
        (ViewSupport::default(), false, false, MsaaSamples::Off),
        (
            ViewSupport {
                msaa_velocity: false,
                ..full
            },
            true,
            false,
            MsaaSamples::Off,
        ),
        (
            ViewSupport {
                msaa_outline: false,
                ..full
            },
            false,
            true,
            MsaaSamples::Off,
        ),
        (
            ViewSupport {
                msaa_scene: true,
                ..Default::default()
            },
            false,
            false,
            MsaaSamples::X4,
        ),
    ] {
        let mut settings = view_settings();
        settings.samples = MsaaSamples::X4;
        settings.motion_vectors = motion;
        settings.auto_exposure = Some(Default::default());
        settings.ssr = true;
        settings.resolve_device_settings(support, outline, |_, _| {});
        assert_eq!(settings.samples, expected);
        assert_eq!(settings.auto_exposure.is_some(), support.storage_compute);
        assert_eq!(settings.ssr, support.storage_compute);
    }
}

// Keep the offset checks in the defining module so private uniform fields stay private.
impl ViewData {
    pub(in crate::gpu) const LAYOUT: &[(&str, usize, usize)] = {
        macro_rules! fields {
            ($($field:ident => $offset:literal),+ $(,)?) => {
                &[$((stringify!($field),std::mem::offset_of!(ViewData,$field),$offset)),+]
            };
        }
        fields! {
            world_to_clip => 0,
            clip_to_world => 64,
            eye => 128,
            forward => 144,
            ambient => 160,
            sky_color => 176,
            counts => 192,
            shadow_matrices => 208,
            shadow_splits => 400,
            shadow_depth_axis => 416,
            shadow_texel_sizes => 432,
            shadow_inverse_depth_spans => 448,
            sky_zenith => 464,
            sky_ground => 480,
            fog => 496,
            cluster => 576,
            reflection_view => 624,
            environment => 640,
            scene_color_bounds => 656,
            attachment_inverse_size => 672,
            prev_world_to_clip => 688,
            temporal => 752,
            camera_world_origin => 768,
            globals => 784,
            cloud_shadow_bounds => 880,
            cloud_shadow_direction => 896,
            decal_view => 912,
        }
    };
}

#[test]
fn restricted_compute_downgrades_only_affected_effects() {
    use crate::gpu::{auto_exposure, pipeline::PipelineSkip3d::Layout, reflectance};
    use nara_render_core::gpu::{
        PipelineRequirementViolation::WorkgroupStorage, device_capability_limits,
    };
    for (storage, invocations) in [(0, 256), (128, 256), (16384, 32)] {
        let limits = device_capability_limits(
            &wgpu::Limits {
                max_compute_workgroup_storage_size: storage,
                max_compute_invocations_per_workgroup: invocations,
                ..Default::default()
            },
            wgpu::DownlevelFlags::all(),
            wgpu::Features::empty(),
        );
        let histogram = auto_exposure::stage(0).1.check(&limits);
        if storage == 128 {
            assert_eq!(
                histogram,
                Err(WorkgroupStorage {
                    required: 256,
                    available: 128
                })
            );
            auto_exposure::stage(1).1.check(&limits).unwrap();
        }
        let support = ViewSupport {
            limits,
            storage_compute: true,
            ssr_error: reflectance::check_layout(&limits).err().map(Layout),
            exposure_error: histogram.err().map(Layout),
            ..Default::default()
        };
        let mut settings = view_settings();
        settings.ssr = true;
        settings.auto_exposure = Some(Default::default());
        settings.motion_vectors = true;
        settings.gtao = Some(Default::default());
        settings.resolve_device_settings(support, false, |_, _| {});
        assert_eq!(settings.ssr, storage == 128);
        assert!(settings.auto_exposure.is_none());
        assert!(settings.motion_vectors && settings.gtao.is_some());
    }
}

#[test]
fn ssr_policy_aligns_with_post_hardware_msaa_and_budget() {
    use crate::gpu::pipeline::PipelineSkip3d;
    use nara_render_settings::{PlatformTier, RenderQualityTier, RuntimeRenderProfile};

    let mut compact_high = RuntimeRenderProfile::for_tier(PlatformTier::MinimalTest).resolve();
    compact_high.quality = RenderQualityTier::High;
    assert!(compact_high.allows_ssr(false) && !compact_high.allows_ssr(true));

    // CompactTbdr + 4x MSAA (hardware supported): SSR skipped with Budget.
    let support_msaa = ViewSupport {
        storage_compute: true,
        msaa_scene: true,
        scene_format: Some(wgpu::TextureFormat::Rgba16Float),
        ..Default::default()
    };
    let mut skipped = Vec::new();
    let mut settings = view_settings();
    settings.samples = MsaaSamples::X4;
    settings.ssr = true;
    settings.resolve_device_settings(support_msaa, false, |name, reason| {
        skipped.push((name, reason));
    });
    settings.apply_render_policy(compact_high, |name, reason| {
        skipped.push((name, reason));
    });
    assert_eq!(settings.samples, MsaaSamples::X4);
    assert!(!settings.produces_ssr(4));
    // Admission can lower coverage without mutating the camera.
    assert!(settings.produces_ssr(1));
    assert!(skipped.is_empty());

    // CompactTbdr + 4x MSAA downgraded by device to Off: SSR stays enabled on High.
    let support_no_msaa = ViewSupport {
        storage_compute: true,
        msaa_scene: false,
        scene_format: Some(wgpu::TextureFormat::Rgba16Float),
        ..Default::default()
    };
    let mut skipped = Vec::new();
    let mut settings = view_settings();
    settings.samples = MsaaSamples::X4;
    settings.ssr = true;
    settings.resolve_device_settings(support_no_msaa, false, |name, reason| {
        skipped.push((name, reason));
    });
    settings.apply_render_policy(compact_high, |name, reason| {
        skipped.push((name, reason));
    });
    assert_eq!(settings.samples, MsaaSamples::Off);
    assert!(settings.ssr);
    assert_eq!(
        skipped,
        vec![(
            "msaa",
            PipelineSkip3d::Msaa(wgpu::TextureFormat::Rgba16Float)
        )]
    );

    // Low quality skips SSR with Quality even at 1x.
    let compact_low = RuntimeRenderProfile::for_tier(PlatformTier::MinimalTest).resolve();
    let mut skipped = Vec::new();
    let mut settings = view_settings();
    settings.samples = MsaaSamples::Off;
    settings.ssr = true;
    settings.apply_render_policy(compact_low, |name, reason| {
        skipped.push((name, reason));
    });
    assert!(!settings.ssr);
    assert_eq!(skipped, vec![("reflectance", PipelineSkip3d::Quality)]);

    // Desktop allows 4x MSAA + SSR together.
    let desktop = RuntimeRenderProfile::for_tier(PlatformTier::Desktop).resolve();
    assert!(desktop.allows_ssr(true));
    let mut skipped = Vec::new();
    let mut settings = view_settings();
    settings.samples = MsaaSamples::X4;
    settings.ssr = true;
    settings.resolve_device_settings(support_msaa, false, |name, reason| {
        skipped.push((name, reason));
    });
    settings.apply_render_policy(desktop, |name, reason| {
        skipped.push((name, reason));
    });
    assert_eq!(settings.samples, MsaaSamples::X4);
    assert!(settings.ssr);
    assert!(skipped.is_empty());
}
