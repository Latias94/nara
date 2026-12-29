use nara_core::geom2d::{LineJoin2d, Path2d, StrokeStyle2d};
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
    let mut shape = CachedPath2d::new(
        Path2d::from_polygon(&[Vec2::ZERO, Vec2::X, Vec2::Y], true).unwrap(),
        Default::default(),
    );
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
fn stroke_reuses_local_triangles_across_moves_and_invalidates_on_edits() {
    let points = vec![Vec2::ZERO, Vec2::new(4.0, 0.0), Vec2::new(4.0, 4.0)];
    let style = |width, join| PathStyle2d {
        fill: None,
        stroke: Some((
            StrokeStyle2d {
                width,
                join,
                ..Default::default()
            },
            [1.; 4],
        )),
        ..Default::default()
    };
    let original = style(2., LineJoin2d::Miter { limit: 4. });
    let mut path = CachedPath2d::new(
        Path2d::from_polygon(&points, false).unwrap(),
        original.clone(),
    );
    let first = path.mesh().unwrap().clone();
    for step in 1..=5 {
        path.set_path(Path2d::from_polygon(&points, false).unwrap());
        path.set_style(original.clone());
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
    path.set_style(style(2., LineJoin2d::Bevel));
    assert!(!path.contains_point(tip).unwrap());
    assert!(path.contains_point(Vec2::new(4.2, -0.2)).unwrap());
    path.set_style(style(1., LineJoin2d::Bevel));
    assert!(!path.contains_point(Vec2::new(1.0, 0.75)).unwrap());
    path.set_path(Path2d::from_polygon(&[Vec2::ZERO, Vec2::X * 6.0], false).unwrap());
    assert_eq!(path.hit_test_distance(Vec2::new(2.0, 2.0)).unwrap(), 1.5);
    assert_eq!(path.revision(), 3);
    assert_eq!(path.stats().builds, 4);
    path.set_path(Path2d::from_polygon(&[Vec2::ZERO; 2], false).unwrap());
    assert!(path.bounds().is_err());
    assert_eq!(path.stats().builds, 4);
}

#[test]
fn convex_fill_queries_use_the_cached_triangles() {
    let mut polygon = CachedPath2d::new(
        Path2d::from_polygon(&[Vec2::ZERO, Vec2::X, Vec2::Y], true).unwrap(),
        Default::default(),
    );
    for _ in 0..6 {
        assert!(polygon.contains_point(Vec2::splat(0.5)).unwrap());
    }
    assert_eq!(polygon.stats(), CacheStats { builds: 1, hits: 5 });
    assert_eq!(polygon.bounds().unwrap().max, Vec2::ONE);
    assert!(!polygon.contains_point(Vec2::ONE).unwrap());
    assert!((polygon.hit_test_distance(Vec2::ONE).unwrap() - 0.5_f32.sqrt()).abs() < 1e-6);
    polygon.set_style(PathStyle2d {
        fill: Some([0.5; 4]),
        ..Default::default()
    });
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

mod vector_terrain_sdf {
    use nara_app::App;
    use nara_asset::{AssetPlugin, Assets};
    use nara_core::{
        Vec2, Vec4,
        geom2d::{LineCap2d, LineJoin2d, Path2d, StrokeStyle2d},
        spline::BezierKnot2d,
    };
    use nara_render_2d::prelude::*;
    use nara_render_data::{LightOccluder2d, LightOccluderShape2d};
    use nara_scene::{Spline2d, spatial::SpatialPlugin};
    use std::time::Duration;

    fn vector(stroked: bool) -> VectorShape2d {
        let mut path = Path2d::from_polygon(
            &[
                (0., 0.),
                (240., 0.),
                (240., 80.),
                (180., 80.),
                (180., 150.),
                (0., 150.),
            ]
            .map(Vec2::from),
            true,
        )
        .unwrap();
        path.move_to(Vec2::new(48., 45.)).unwrap();
        path.line_to(Vec2::new(48., 105.)).unwrap();
        path.quad_to(Vec2::new(170., 75.), Vec2::new(48., 45.))
            .unwrap();
        path.close().unwrap();
        let stroke = StrokeStyle2d {
            width: 5.,
            cap: LineCap2d::Round,
            join: LineJoin2d::Round,
            dash_pattern: vec![14., 10.],
            ..Default::default()
        };
        VectorShape2d::new(
            path,
            PathStyle2d {
                stroke: stroked.then_some((stroke, [1.; 4])),
                ..Default::default()
            },
        )
    }
    fn spline(points: &[(f32, f32)], closed: bool) -> Spline2d {
        Spline2d::try_bezier(
            points
                .iter()
                .map(|&p| {
                    let position = Vec2::from(p);
                    BezierKnot2d {
                        position,
                        handle_in: position,
                        handle_out: position,
                    }
                })
                .collect::<Vec<_>>(),
            closed,
        )
        .unwrap()
    }
    fn island() -> Spline2d {
        spline(
            &[
                (-100., -60.),
                (100., -60.),
                (100., 60.),
                (0., 34.),
                (-100., 60.),
            ],
            true,
        )
    }
    fn terrain() -> SplineTerrain2d {
        let mut terrain = SplineTerrain2d {
            generate_collider: true,
            generate_occluder: true,
            ..Default::default()
        };
        terrain.profile.edges.push(TerrainEdgeRange2d {
            min_angle_deg: 45.,
            max_angle_deg: 135.,
            thickness: 6.,
            offset: 0.,
            uv_scale: 0.01,
            sprite_region: None,
            priority: 1,
        });
        terrain
    }
    #[test]
    fn feather_never_participates_in_picking_including_holes_and_concavities() {
        let mut v = vector(false);
        let path = &mut v.0;
        let bounds = path.bounds().unwrap();
        assert_eq!(
            (bounds.min, bounds.max),
            (Vec2::ZERO, Vec2::new(240., 150.))
        );
        for point in [(-0.5, 10.), (48.5, 75.), (180.5, 95.)].map(Vec2::from) {
            assert!(!path.contains_point(point).unwrap());
            assert!((path.hit_test_distance(point).unwrap() - 0.5).abs() < 1e-5);
        }
        assert!(path.contains_point(Vec2::new(47.5, 75.)).unwrap());
        let geometry = path.mesh().unwrap().clone();
        assert!(
            geometry
                .vertices()
                .iter()
                .any(|v| v.position.x < 0. && v.color[3] == 0.)
        );
        assert_eq!(
            Mesh2dAsset::from_cooked(&geometry.encode_cooked().unwrap()).unwrap(),
            geometry
        );
        let mut app = App::new();
        app.add_plugins((AssetPlugin, SpatialPlugin, Mesh2dPlugin))
            .unwrap();
        let id = app.world_mut().unwrap().spawn((v, Pickable2d)).id();
        app.update_with_delta(Duration::ZERO).unwrap();
        let handle = app.world().get::<Mesh2d>(id).unwrap().mesh;
        let revision = app
            .world()
            .resource::<Assets<Mesh2dAsset>>()
            .slot_revision(handle);
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        assert_eq!(
            revision,
            world
                .resource::<Assets<Mesh2dAsset>>()
                .slot_revision(handle)
        );
        assert_eq!(
            nara_picking::pick_mesh_2d(world, Vec2::new(48.5, 75.), RenderLayers::default()),
            None
        );
        assert_eq!(
            nara_picking::pick_mesh_2d(world, Vec2::new(44., 75.), RenderLayers::default()),
            Some(id)
        );
        app.world_mut()
            .unwrap()
            .entity_mut(id)
            .remove::<VectorShape2d>();
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(app.world().get::<Mesh2d>(id).is_none());
        assert!(
            !app.world()
                .resource::<Assets<Mesh2dAsset>>()
                .contains(handle)
        );
    }

    #[test]
    fn dashed_round_caps_exclude_feather_and_rebuild_once_after_coalesced_edits() {
        let mut shape = vector(true).0;
        assert!(shape.contains_point(Vec2::new(15., -1.)).unwrap());
        assert!(!shape.contains_point(Vec2::new(19., -1.)).unwrap());
        assert!(!shape.contains_point(Vec2::new(7., -3.)).unwrap());
        assert!((shape.hit_test_distance(Vec2::new(7., -3.)).unwrap() - 0.5).abs() < 1e-4);
        let bounds = shape.bounds().unwrap();
        let mut style = shape.style().clone();
        style.aa_feather_px = 0.;
        shape.set_style(style.clone());
        style.fill = Some([0.3; 4]);
        shape.set_style(style);
        assert_eq!(shape.bounds().unwrap(), bounds);
        assert_eq!(shape.stats().builds, 2);
    }

    #[test]
    fn terrain_reuses_static_slots_and_retires_geometry_on_edits() {
        let mut app = App::new();
        app.add_plugins((
            AssetPlugin,
            SpatialPlugin,
            Mesh2dPlugin,
            SplineTerrain2dPlugin,
        ))
        .unwrap();
        let ridge = spline(&[(-100., 0.), (-48., 15.), (20., -15.), (90., 10.)], false);
        let id = app.world_mut().unwrap().spawn((island(), terrain())).id();
        for source in [island(), ridge] {
            app.world_mut()
                .unwrap()
                .entity_mut(id)
                .insert(source.clone());
            app.update_with_delta(Duration::ZERO).unwrap();
            let world = app.world();
            assert!(
                world.get::<SplineTerrainError>(id).is_none(),
                "{:?}",
                world.get::<SplineTerrainError>(id)
            );
            let cache = world.get::<SplineTerrainCache2d>(id).unwrap();
            let stats = cache.stats();
            let handles = cache.handles().to_vec();
            let slots = world.resource::<Assets<Mesh2dAsset>>();
            assert_eq!(slots.len(), handles.len());
            let revisions: Vec<_> = handles.iter().map(|&h| slots.slot_revision(h)).collect();
            let outline = world.get::<SplineTerrainCollisionOutline2d>(id).unwrap();
            assert_eq!(outline.closed, source.is_closed());
            let flattened =
                nara_core::geom2d::flatten_path(&Path2d::from_spline(&source, 0.25).unwrap(), 0.25)
                    .unwrap();
            assert_eq!(&*outline.polyline(), flattened[0]);
            if source.is_closed() {
                assert_eq!(handles.len(), 2);
                let Some(LightOccluderShape2d::Polygon(poly)) = world.get(id) else {
                    panic!("missing polygon")
                };
                assert_eq!(poly.as_slice(), &*outline.points);
                assert!(poly.as_slice().len() <= 64);
                assert!(world.get::<LightOccluder2d>(id).is_some());
            } else {
                assert_eq!(handles.len(), 1);
                assert!(world.get::<LightOccluder2d>(id).is_none());
                assert_eq!(
                    cache
                        .children()
                        .iter()
                        .filter(|&&child| world.get::<LightOccluder2d>(child).is_some())
                        .count(),
                    3
                );
            }
            app.update_with_delta(Duration::ZERO).unwrap();
            let world = app.world();
            let cache = world.get::<SplineTerrainCache2d>(id).unwrap();
            assert_eq!(
                cache.stats(),
                CacheStats {
                    builds: stats.builds,
                    hits: stats.hits + 1
                }
            );
            assert_eq!(cache.handles(), handles);
            for (handle, revision) in handles.into_iter().zip(revisions) {
                assert_eq!(
                    world
                        .resource::<Assets<Mesh2dAsset>>()
                        .slot_revision(handle),
                    revision
                );
            }
        }
        let world = app.world_mut().unwrap();
        let mut profile = world.get_mut::<SplineTerrain2d>(id).unwrap();
        profile.profile.edges[0].thickness = 8.;
        profile.generate_occluder = false;
        profile.generate_collider = false;
        app.update_with_delta(Duration::ZERO).unwrap();
        let cache = app.world().get::<SplineTerrainCache2d>(id).unwrap();
        assert_eq!(cache.stats().builds, 3);
        assert_eq!(cache.children().len(), 1);
        assert!(
            app.world()
                .get::<SplineTerrainCollisionOutline2d>(id)
                .is_none()
        );
        app.world_mut().unwrap().entity_mut(id).despawn();
        assert!(app.world().resource::<Assets<Mesh2dAsset>>().is_empty());
    }

    #[test]
    fn occluder_budget_is_independent_of_collision_detail() {
        let points: Vec<_> = (0..128)
            .map(|i| {
                let v = Vec2::from_angle(i as f32 * std::f32::consts::TAU / 128.) * 100.;
                (v.x, v.y)
            })
            .collect();
        let mut config = terrain();
        config.occluder_max_vertices = 256;
        let built = compile_spline_terrain(&spline(&points, true), &config).unwrap();
        assert_eq!(built.collider_outline.points.len(), 128);
        let reduced = built.occluder_outline.unwrap();
        assert!(reduced.len() <= 64 && LightOccluderShape2d::valid_polygon(&reduced));
    }

    #[test]
    fn all_primitives_bind_one_stock_material() {
        use SdfPrimitive2d::*;
        for (kind, primitive) in [
            Circle { radius: 5. },
            Ellipse {
                radii: Vec2::new(5., 3.),
            },
            RoundedRect {
                size: Vec2::splat(8.),
                radii: Vec4::ONE,
            },
            Capsule {
                half_length: 4.,
                radius: 2.,
            },
            Ring {
                outer_radius: 8.,
                inner_radius: 6.,
            },
            RegularPolygon {
                radius: 5.,
                sides: 6,
            },
            Star {
                outer_radius: 9.,
                inner_radius: 4.,
                points: 5,
            },
        ]
        .into_iter()
        .enumerate()
        {
            let shape = SdfShape2d {
                primitive,
                ..Default::default()
            };
            let material = sdf_shape_from(&shape).unwrap();
            assert_eq!(material.generation().declaration().id(), "nara.sdf_shape");
            assert_eq!(&material.uniform_bytes()[..4], &(kind as f32).to_le_bytes());
            assert!(material.textures().is_empty());
        }
    }
}
