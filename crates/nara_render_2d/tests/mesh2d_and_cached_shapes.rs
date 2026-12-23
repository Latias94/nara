#![cfg(feature = "sprites")]

use std::time::Duration;

use nara_render_2d::{
    material::Vec2,
    mesh2d::{Affine2, mesh_contains_point},
    prelude::*,
};

#[cfg(feature = "shader-reflect")]
#[test]
fn wind_mesh_uses_the_public_material_uniform_and_vertex_entry() {
    let wind =
        MaterialUniformField::new("wind.params", "wind", MaterialParameterKind::Vec4, 0).unwrap();
    let declaration = Material2dDeclaration::new(
        "foliage.wind",
        1,
        AlphaMode::Opaque,
        MaterialParameterLayout::new(vec![wind], 16).unwrap(),
        vec![],
    )
    .unwrap();
    let source = r"
        fn mesh_vertex_displace(position: vec2f, uv: vec2f) -> vec2f {
            let wind = material_parameters.wind;
            let phase = position.y * wind.y + wind.z + nara_view.virtual_elapsed;
            return vec2f(wind.x * (1.0 - uv.y) * sin(phase), 0.0);
        }
        fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {
            return sampled * tint * vec4f(1.0, material_parameters.wind.w, 1.0, 1.0);
        }
    ";
    #[cfg(feature = "shader-wesl")]
    let generation = Material2dGeneration::from_wesl(
        declaration,
        nara_render_2d::material::WeslSource::new("materials/wind.2d.wesl", source),
        |path, _| Err(format!("unexpected import {path}")),
    )
    .unwrap();
    #[cfg(not(feature = "shader-wesl"))]
    let generation = Material2dGeneration::from_shader_source(declaration, source).unwrap();
    let binding = generation
        .bind_values(
            [(
                "wind.params".into(),
                MaterialParameterValue::Vec4([0.5, 1.0, 0.25, 0.9]),
            )]
            .into(),
            Default::default(),
        )
        .unwrap();
    let mut assets = Default::default();
    let mut shape = CachedPolygon2d::new(vec![Vec2::ZERO, Vec2::X, Vec2::Y], [1.0; 4]);
    let mesh = Mesh2d::from_geometry(&mut assets, shape.mesh().unwrap().clone()).unwrap();
    assert_eq!(binding.extension(), Mesh2dMaterialExtension::Fragment);
    for invalid in [
        Vec2::NEG_X,
        Vec2::splat(f32::INFINITY),
        Vec2::splat(f32::NAN),
    ] {
        assert_eq!(
            binding.clone().with_vertex_displacement(invalid),
            Err(Mesh2dMaterialError::InvalidBounds)
        );
    }
    let material = binding
        .with_mesh_extension(Mesh2dMaterialExtension::VertexDisplacement {
            max_offset: Vec2::X * 0.5,
        })
        .unwrap();
    let (mesh, material) = mesh.into_material_bundle(material);
    assert_eq!(material.uniform_bytes().len(), 16);
    assert!(material.textures().is_empty());
    assert_eq!(material.fallback(), WebGpuFallbackPolicy::Stock);
    assert_eq!(assets.get(mesh.mesh), Some(shape.mesh().unwrap()));
}

#[test]
fn ribbon_reuses_local_triangles_across_moves_and_invalidates_on_edits() {
    let points = vec![Vec2::ZERO, Vec2::new(4.0, 0.0), Vec2::new(4.0, 4.0)];
    let style = PolylineStyle2d {
        width: 2.0,
        ..Default::default()
    };
    let mut path = CachedPolyline2d::new(points.clone(), style);
    let first = path.mesh().unwrap().clone();
    for step in 1..=5 {
        path.set_points(&points);
        path.set_style(style);
        let mesh = path.mesh().unwrap();
        assert!(std::ptr::eq(first.vertices(), mesh.vertices()));
        assert!(std::ptr::eq(first.indices(), mesh.indices()));
        let translation = Vec2::new(step as f32, -3.0);
        assert!(mesh_contains_point(
            mesh,
            Affine2::from_translation(translation),
            translation + Vec2::X,
            None
        ));
    }
    assert_eq!(path.stats(), CacheStats { builds: 1, hits: 5 });
    let bounds = path.bounds().unwrap();
    assert!(bounds.min.abs_diff_eq(Vec2::new(0.0, -1.0), 1e-6));
    assert!(bounds.max.abs_diff_eq(Vec2::new(5.0, 4.0), 1e-6));
    let tip = Vec2::new(4.9, -0.9);
    assert!(path.contains_point(tip).unwrap());
    path.set_style(PolylineStyle2d {
        join: PolylineJoin2d::Bevel,
        ..style
    });
    assert!(!path.contains_point(tip).unwrap());
    assert!(path.contains_point(Vec2::new(4.2, -0.2)).unwrap());
    path.set_style(PolylineStyle2d {
        width: 1.0,
        ..path.style()
    });
    assert!(!path.contains_point(Vec2::new(1.0, 0.75)).unwrap());
    path.set_points(&[Vec2::ZERO, Vec2::X * 6.0]);
    assert_eq!(path.hit_test_distance(Vec2::new(2.0, 2.0)).unwrap(), 1.5);
    assert_eq!(path.revision(), 3);
    assert_eq!(path.stats().builds, 4);
    path.set_points(&[Vec2::ZERO; 2]);
    assert!(path.bounds().is_err());
    assert_eq!(path.stats().builds, 4);
}

#[test]
fn convex_fill_queries_use_the_cached_triangles() {
    let mut polygon = CachedPolygon2d::new(vec![Vec2::ZERO, Vec2::X, Vec2::Y], [1.0; 4]);
    for _ in 0..6 {
        assert!(polygon.contains_point(Vec2::splat(0.5)).unwrap());
    }
    assert_eq!(polygon.stats(), CacheStats { builds: 1, hits: 5 });
    assert_eq!(polygon.bounds().unwrap().max, Vec2::ONE);
    assert!(!polygon.contains_point(Vec2::ONE).unwrap());
    assert!((polygon.hit_test_distance(Vec2::ONE).unwrap() - 0.5_f32.sqrt()).abs() < 1e-6);
    polygon.set_style([0.5; 4]);
    assert_eq!(polygon.mesh().unwrap().vertices()[0].color, [0.5; 4]);
    assert_eq!(polygon.stats().builds, 2);
}

#[test]
fn preview_predicts_capacity_expiry_and_reduced_webgpu_limits() {
    let cpu = ParticleEmitterConfig {
        max_particles: 4,
        burst: 2,
        rate: 4.0,
        ..Default::default()
    };
    let gpu = GpuParticleEmitter2d {
        max_particles: 8,
        initial_burst: 5,
        one_shot: true,
        lifetime_min: 0.5,
        lifetime_max: 0.5,
        ..Default::default()
    };
    let mut preview = Particle2dPreview::new(Some(&cpu), Some(&gpu)).unwrap();
    let full = Particle2dLimits::default();
    let tick = Duration::from_millis(250);
    preview.step(Duration::ZERO);
    assert_eq!(evaluate_particle2d_budget(&preview, full).active_gpu, 0);
    preview.step(tick);
    let report = evaluate_particle2d_budget(&preview, full);
    assert_eq!(report.tier, Particle2dTier::FullGpuCompute);
    assert_eq!((report.active_cpu, report.active_gpu), (3, 5));
    assert_eq!((report.cpu_capacity, report.gpu_capacity), (4, 8));
    assert_eq!(report.estimated_instance_bytes, 3 * 56 + 5 * 36);
    assert_eq!(report.estimated_gpu_pool_bytes, 8 * 40 + 4 + 32 + 128);
    for limits in [
        Particle2dLimits {
            compute_shaders: false,
            ..full
        },
        Particle2dLimits {
            max_storage_buffers_per_shader_stage: 3,
            ..full
        },
        Particle2dLimits {
            max_storage_buffer_binding_size: 255,
            ..full
        },
    ] {
        let fallback = evaluate_particle2d_budget(&preview, limits);
        assert_eq!(fallback.tier, Particle2dTier::CpuFallback);
        assert_eq!((fallback.active_cpu, fallback.active_gpu), (8, 0));
        assert_eq!(fallback.estimated_gpu_pool_bytes, 0);
    }
    preview.step(tick);
    assert_eq!(evaluate_particle2d_budget(&preview, full).active_cpu, 4);
    preview.step(tick);
    assert_eq!(evaluate_particle2d_budget(&preview, full).active_gpu, 0);
}

#[test]
fn seeded_gpu_preview_replays_the_same_variable_lifetimes() {
    let run = || {
        let emitter = GpuParticleEmitter2d {
            initial_burst: 24,
            max_particles: 24,
            one_shot: true,
            seed: 73,
            ..Default::default()
        };
        let mut preview = Particle2dPreview::new(None, Some(&emitter)).unwrap();
        (0..20)
            .map(|_| {
                preview.step(Duration::from_millis(100));
                evaluate_particle2d_budget(&preview, Particle2dLimits::default()).active_gpu
            })
            .collect::<Vec<_>>()
    };
    let counts = run();
    assert!(counts.iter().any(|n| (1..24).contains(n)));
    assert_eq!(counts, run());
}

#[test]
fn rebound_weighted_triangle_picks_follow_the_mirrored_arm() {
    let rig = Skeleton2d {
        joints: vec![Default::default(); 2],
    };
    let rest = [Affine2::IDENTITY, Affine2::from_translation(Vec2::X * 2.0)];
    let bones = rig.rebind_rest_pose(Affine2::IDENTITY, &rest).unwrap();
    let vertices =
        [Vec2::ZERO, Vec2::new(3.0, 0.0), Vec2::new(3.0, 1.0)].map(|position| Mesh2dVertex {
            position,
            uv: position,
            color: [1.0; 4],
        });
    let mesh = Mesh2dAsset::new_skinned(
        vertices.to_vec(),
        vec![0, 1, 2],
        vec![
            SkinWeight2d::rigid(0),
            SkinWeight2d::rigid(1),
            SkinWeight2d::rigid(1),
        ],
    )
    .unwrap();
    let bend = Affine2::from_cols(Vec2::Y, -Vec2::X, rest[1].translation);
    let palette = [bones[0].inverse_bind(), bend * bones[1].inverse_bind()];
    let mirror = Affine2::from_scale(Vec2::new(-1.0, 1.0));
    let inside = Vec2::new(-1.125, 0.75);
    assert!(mesh_contains_point(&mesh, mirror, inside, Some(&palette)));
    assert!(!mesh_contains_point(&mesh, mirror, -inside, Some(&palette)));
    assert!(!mesh_contains_point(&mesh, mirror, inside, None));
}
