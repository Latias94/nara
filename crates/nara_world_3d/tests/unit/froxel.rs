use super::{
    VolumetricFogFeature3d,
    tiles::{TileMask, build_masks, tile_count},
};
use nara_core::{Aabb3d, Mat4, Vec3};
use nara_render_3d::{EffectPsoView3d, RenderFeature3d};

#[test]
fn recipes_deduplicate_shared_and_attachment_independent_pipelines() {
    let fog = VolumetricFogFeature3d::default();
    let clouds = crate::VolumetricCloudsFeature3d::default();
    let mut keys = Vec::new();
    for sample_count in [1, 4, 1] {
        let view = EffectPsoView3d {
            color_format: wgpu::TextureFormat::Rgba16Float,
            depth_format: Some(wgpu::TextureFormat::Depth32Float),
            sample_count,
        };
        fog.collect_pso_recipes(&view, &mut keys);
        clouds.collect_pso_recipes(&view, &mut keys);
    }
    assert_eq!(keys.len(), 7);
    assert_ne!(fog.pso_shader_fingerprint(), [0; 32]);
    assert_ne!(
        fog.pso_shader_fingerprint(),
        clouds.pso_shader_fingerprint()
    );
    assert_eq!(
        fog.pso_shader_fingerprint(),
        VolumetricFogFeature3d::default().pso_shader_fingerprint()
    );
}

#[test]
fn near_plane_eye_and_degenerate_projections_keep_all_xy_and_clear_unused_bits() {
    let grid = [128, 72, 64];
    assert_eq!(size_of::<TileMask>(), 8);
    assert_eq!(tile_count(grid), 2304);
    let mut masks = vec![TileMask::default(); tile_count(grid)];
    let clip = nara_render_3d::CameraProjection::Perspective {
        fov_y: 1.0,
        near: 0.1,
        far: None,
    }
    .projection_matrix(nara_render_core::ViewportRect::new(0, 0, 128, 72).unwrap())
    .unwrap();
    for (center, extent, projection) in [
        (Vec3::ZERO, 2.0, clip),
        (Vec3::new(0.05, 0.0, -0.11), 0.02, clip),
        (-Vec3::Z, 0.1, Mat4::ZERO),
    ] {
        let bounds = Aabb3d::from_center_half_extents(center, Vec3::splat(extent)).unwrap();
        for count in [64, 33, 32, 0] {
            build_masks(
                &mut masks,
                grid,
                projection,
                [0.1, 100.0, 1.0, 1000f32.ln()],
                std::iter::repeat_n(bounds, count),
            );
            let expected = ((1u128 << count) - 1) as u64;
            for mask in &masks[..16 * 9] {
                let [lo, hi]: [u32; 2] = bytemuck::cast(*mask);
                assert_eq!((u64::from(hi) << 32) | u64::from(lo), expected);
            }
        }
    }
}

#[test]
fn jittered_reverse_z_and_non_linear_slices_cover_all_samples() {
    let grid = [33, 19, 27];
    let mut masks = vec![TileMask::default(); tile_count(grid)];
    use nara_render_3d::CameraProjection;
    for camera in [
        CameraProjection::Perspective {
            fov_y: 1.1,
            near: 0.1,
            far: Some(100.0),
        },
        CameraProjection::Perspective {
            fov_y: 1.1,
            near: 0.1,
            far: None,
        },
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 4.0,
            near: 0.1,
            far: 100.0,
        },
    ] {
        let projection = camera
            .projection_matrix(nara_render_core::ViewportRect::new(0, 0, 140, 100).unwrap())
            .unwrap();
        let clip = Mat4::from_translation(Vec3::new(0.026, -0.048, 0.0)) * projection;
        for exponent in [0.5, 1.0, 2.0] {
            let range = [0.1, 100.0, exponent, 1000f32.ln()];
            for z in 0..grid[2] {
                let x = (z * 7) % grid[0];
                let y = (z * 3) % grid[1];
                let depth = range[0]
                    * (((z as f32 + 0.9) / grid[2] as f32).powf(exponent) * range[3]).exp();
                let p = clip * Vec3::new(0.0, 0.0, -depth).extend(1.0);
                let ndc = Vec3::new(
                    (2 * x + 1) as f32 / grid[0] as f32 - 1.0,
                    1.0 - (2 * y + 1) as f32 / grid[1] as f32,
                    p.z / p.w,
                );
                let point = clip.inverse().project_point3(ndc);
                let bounds = Aabb3d::from_center_half_extents(point, Vec3::splat(0.001)).unwrap();
                build_masks(&mut masks, grid, clip, range, std::iter::once(bounds));
                let index = x / 8 + 5 * (y / 8 + 3 * (z / 4));
                assert_eq!(bytemuck::cast::<_, [u32; 2]>(masks[index as usize]), [1, 0]);
                assert!(
                    masks
                        .iter()
                        .any(|m| bytemuck::cast::<_, [u32; 2]>(*m) == [0, 0])
                );
            }
        }
    }
}
