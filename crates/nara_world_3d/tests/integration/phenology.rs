use std::collections::HashSet;

use nara_core::{Color, Vec3};
use nara_scene::EnvironmentFrame3d;
use nara_world_3d::{
    PART_BARK, PART_BLOSSOM, PART_LEAF, ProceduralTree3d, TreeParams, TreeSpecies3d,
};

#[test]
fn tree_lods_keep_original_cluster_ids_and_seasonal_parts() {
    for species in [
        TreeSpecies3d::Yamazakura,
        TreeSpecies3d::Momiji,
        TreeSpecies3d::Sugi,
        TreeSpecies3d::Oak,
        TreeSpecies3d::Pine,
        TreeSpecies3d::Birch,
        TreeSpecies3d::Willow,
        TreeSpecies3d::Ash,
        TreeSpecies3d::Aspen,
    ] {
        let params = TreeParams::from_species(species, 141);
        let tree = ProceduralTree3d::generate(&params).unwrap();
        assert_eq!(
            tree.skeleton,
            ProceduralTree3d::generate(&params).unwrap().skeleton
        );
        assert_eq!(tree.skeleton.branches[0].parent, None);
        assert!(
            tree.skeleton
                .branches
                .iter()
                .enumerate()
                .skip(1)
                .all(|(index, branch)| branch.parent.is_some_and(|parent| parent < index))
        );
        let mut ids = HashSet::new();
        assert!(
            tree.skeleton
                .branches
                .iter()
                .all(|branch| ids.insert(branch.cluster_id))
        );
        assert!(
            tree.skeleton
                .clusters
                .iter()
                .all(|cluster| ids.insert(cluster.cluster_id)
                    && cluster.branch < tree.skeleton.branches.len())
        );
        let expected: HashSet<_> = tree
            .skeleton
            .clusters
            .iter()
            .map(|cluster| (cluster.cluster_id, cluster.part_flags))
            .collect();
        assert_eq!(
            expected.iter().any(|(_, part)| *part == PART_BLOSSOM),
            species == TreeSpecies3d::Yamazakura
        );
        let mut near_cards = HashSet::new();
        for (level, mesh) in tree.canopy().iter().enumerate() {
            let aux = mesh.aux().unwrap();
            assert_eq!(aux.len(), mesh.positions().len());
            for (row, uv) in aux
                .iter()
                .zip(mesh.attributes().tex_coords_1.as_ref().unwrap())
            {
                assert_eq!(uv.x.floor() as u32, row.cluster_id >> 20);
                assert!(((uv.x.fract() - 0.25) * 2.0 - row.thickness).abs() < 0.001);
            }
            assert!(
                aux.iter()
                    .zip(mesh.attributes().normals.as_ref().unwrap())
                    .any(|(vertex, &normal)| Vec3::from_array(vertex.geo_normal).dot(normal) < 0.7)
            );
            let cards: HashSet<_> = aux
                .iter()
                .map(|row| (row.cluster_id, row.part_flags))
                .collect();
            // The first card retains its skeleton ID. Every coarser card must also exist at LOD0.
            let actual: HashSet<_> = cards.intersection(&expected).copied().collect();
            if level == 0 {
                assert_eq!(actual, expected);
                near_cards = cards;
            } else {
                assert!(cards.is_subset(&near_cards));
                assert_eq!(
                    actual.len(),
                    expected.len().min([usize::MAX, 120, 60][level])
                );
                for part in [PART_LEAF, PART_BLOSSOM] {
                    assert_eq!(
                        actual.iter().any(|pair| pair.1 == part),
                        expected.iter().any(|pair| pair.1 == part)
                    );
                }
            }
            assert!(aux.iter().all(|row| {
                (row.part_flags == PART_LEAF || row.part_flags == PART_BLOSSOM)
                    && Vec3::from_array(row.geo_normal).is_normalized()
                    && [
                        row.thickness,
                        row.wind_bend_weight,
                        row.wind_tip_weight,
                        row.wind_phase,
                        row.accumulation_weight,
                    ]
                    .into_iter()
                    .all(|weight| (0.0..=1.0).contains(&weight))
            }));
            assert!(
                aux.iter()
                    .map(|row| row.accumulation_weight)
                    .any(|reception| reception > 0.9)
            );
        }
        for mesh in tree.bark() {
            assert!(
                mesh.aux()
                    .unwrap()
                    .iter()
                    .all(|row| row.part_flags == PART_BARK)
            );
        }
    }
}

#[test]
fn seasonal_tints_keep_the_authored_leaf_and_tip_pigments() {
    let mut params = TreeParams::from_species(TreeSpecies3d::Momiji, 11);
    params.branch_levels = 1;
    params.branch_count = 3;
    let year_round = ProceduralTree3d::generate(&params).unwrap();
    let winter = EnvironmentFrame3d::from_cyclic_phase(3.0);
    assert_eq!(year_round.phenology().sample(&winter).leaf_density, 1.0);

    params.phenology = Some(params.species.phenology());
    let seasonal = ProceduralTree3d::generate(&params).unwrap();
    assert_eq!(seasonal.phenology(), params.phenology.as_ref().unwrap());
    assert_eq!(seasonal.phenology().sample(&winter).leaf_density, 0.0);
    assert_eq!(seasonal.canopy(), year_round.canopy());
    let atlas = seasonal.canopy_albedo.content_hash();
    assert_eq!(atlas, year_round.canopy_albedo.content_hash());
    for recolored in [
        TreeParams {
            leaf_color: Color::rgb(0.73, 0.29, 0.23),
            ..params.clone()
        },
        TreeParams {
            leaf_tip_color: Color::rgb(0.62, 0.17, 0.42),
            ..params
        },
    ] {
        let recolored = ProceduralTree3d::generate(&recolored).unwrap();
        assert_ne!(atlas, recolored.canopy_albedo.content_hash());
        assert_eq!(recolored.phenology(), seasonal.phenology());
    }
}

#[test]
fn climate_curves_blend_adjacent_seasons_and_wrap_smoothly() {
    let cherry = TreeSpecies3d::Yamazakura.phenology();
    let maple = TreeSpecies3d::Momiji.phenology();
    let cedar = TreeSpecies3d::Sugi.phenology();
    let at = |phase| EnvironmentFrame3d::from_cyclic_phase(phase);
    assert_eq!(cherry.sample(&at(0.0)).blossom_density, 1.0);
    assert_eq!(cherry.sample(&at(0.5)).blossom_density, 0.5);
    assert_eq!(cherry.sample(&at(1.0)).leaf_density, 1.0);
    assert_eq!(cherry.sample(&at(3.0)).leaf_density, 0.0);
    assert_eq!(maple.sample(&at(3.0)).leaf_density, 0.0);
    assert!(maple.sample(&at(2.0)).leaf_tint.x > maple.sample(&at(2.0)).leaf_tint.y * 10.0);
    assert_eq!(cedar.sample(&at(3.0)).leaf_density, 1.0);
    assert_eq!(cedar.sample(&at(3.0)).snow_cap_weight, 1.0);
    assert!(cherry.sample(&at(3.999)).blossom_density > 0.999);
    assert_eq!(cherry.sample(&at(4.0)), cherry.sample(&at(0.0)));
}

#[cfg(all(feature = "render", not(target_family = "wasm")))]
#[test]
#[ignore = "requires native Vulkan"]
fn same_tree_entities_render_four_seasons_without_mesh_uploads() {
    use std::sync::Arc;

    use nara_asset::{AssetServer, Assets, model::MeshAsset};
    use nara_core::Vec2;
    use nara_ecs::{Schedule, World};
    use nara_render_3d::{
        AmbientLight, Camera, CameraProjection, DirectionalLight, Gpu3dPass, Mesh3d, MsaaSamples,
        NotShadowCaster, ShadowConfig3d, StandardMaterial, geometry,
    };
    use nara_render_core::{
        Extent2d, ExtractedView, ExtractedViews, PostProcessMode, RenderFrameSourceGeneration,
        RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewportRect,
        build_image_render_frame_packet,
        gpu::{GpuContext, RenderInput, Renderer, readback_rgba8},
    };
    use nara_render_host::write_rgba8_png;
    use nara_scene::{
        EnvironmentHistory3d,
        spatial::{Transform, propagate_spatial, register_spatial},
    };

    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let adapter = gpu.adapter().get_info();
    println!(
        "Four-season capture on {} {:?}",
        adapter.name, adapter.backend
    );
    let extent = Extent2d::new(800, 520).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent)
        .unwrap()
        .with_post_process_mode(PostProcessMode::Disabled);
    let mut renderer = Renderer::new(gpu.clone());
    Gpu3dPass::default()
        .register(renderer.passes_mut())
        .unwrap();
    let mut world = World::new();
    world.init_resource::<AssetServer>();
    world.init_resource::<EnvironmentHistory3d>();
    world.insert_resource(ShadowConfig3d {
        shadow_distance: 40.0,
        cascade_resolution: 1024,
        ..Default::default()
    });
    let instances = [
        (TreeSpecies3d::Yamazakura, -3.4, 58),
        (TreeSpecies3d::Momiji, 3.45, 84),
    ]
    .map(|(species, x, seed)| {
        let tree = ProceduralTree3d::new(&TreeParams {
            phenology: Some(species.phenology()),
            leaf_color: Color::rgb(0.36, 0.36, 0.36),
            leaf_tip_color: Color::rgb(0.88, 0.88, 0.88),
            ..TreeParams::from_species(species, seed)
        })
        .unwrap();
        tree.spawn(&mut world, Transform::from_translation(Vec3::X * x))
            .unwrap()
    });
    let meshes = instances.map(|tree| {
        [tree.bark, tree.canopy].map(|entity| {
            (
                entity,
                world
                    .get::<Mesh3d>(entity)
                    .unwrap()
                    .0
                    .inline_asset()
                    .unwrap()
                    .clone(),
            )
        })
    });
    let mesh_count = world.resource::<Assets<MeshAsset>>().len();
    world.spawn(AmbientLight {
        color: Color::rgb(0.77, 0.87, 1.0),
        intensity: 0.55,
    });
    world.spawn((
        DirectionalLight {
            color: Color::rgb(1.0, 0.93, 0.83),
            intensity: 3.2,
            shadows_enabled: true,
        },
        Transform::from_looking_to(Vec3::ZERO, Vec3::new(0.43, -0.81, -0.31), Vec3::Y).unwrap(),
    ));
    world.spawn((
        Mesh3d::from_mesh(geometry::plane(Vec2::splat(160.0)).unwrap()),
        StandardMaterial::from_color(Color::rgb(0.25, 0.25, 0.25)),
        Transform::IDENTITY,
        NotShadowCaster,
    ));
    let camera = world
        .spawn(Camera {
            pipeline: nara_render_data::CameraPipeline::Pbr3d(
                nara_render_data::Pbr3dCameraConfig {
                    msaa: MsaaSamples::X4,
                    ..Default::default()
                },
            ),

            ..Camera::pbr_3d()
        })
        .id();
    register_spatial(&mut world);
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(&mut world);
    let pose = Transform::from_translation(Vec3::new(1.5, 6.5, 18.0))
        .try_looking_at(Vec3::new(0.0, 3.35, 0.0), Vec3::Y)
        .unwrap();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 10.6,
            near: 0.1,
            far: 70.0,
        }
        .view_mapping(pose.affine().into(), viewport)
        .unwrap(),
        0,
        Some(Color::rgb(0.55, 0.72, 0.88)),
    );
    let mut views = ExtractedViews::default();
    views.push(view);
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut palette = Vec::new();
    let mut shadow_coverage = Vec::new();
    let mut frame = 0;
    for (season, name) in ["spring", "summer", "autumn", "winter"]
        .into_iter()
        .enumerate()
    {
        world.increment_change_tick();
        world.insert_resource(EnvironmentHistory3d::new(
            EnvironmentFrame3d::from_cyclic_phase(season as f32),
        ));
        for _ in 0..if season == 0 { 8 } else { 2 } {
            let packet = build_image_render_frame_packet(generation, frame, &views, image)
                .unwrap()
                .unwrap();
            let (output, report) = renderer
                .render_to_image(&world, &RenderInput::capture(&world, packet))
                .unwrap();
            if frame >= 6 {
                assert_eq!(
                    report.work.created_buffer_calls + report.work.created_texture_calls,
                    0,
                    "{name}: {:?}",
                    report.work
                );
            }
            frame += 1;
            if season == 0 && frame != 8 || season > 0 && frame % 2 != 0 {
                // Settle offscreen completion so Metal's async command buffer callbacks return
                // transient pool leases before the next steady-state frame.
                drop(output);
                gpu.device()
                    .poll(wgpu::PollType::Wait {
                        submission_index: Some(report.submission),
                        timeout: Some(std::time::Duration::from_secs(10)),
                    })
                    .unwrap();
                renderer.poll_gpu().unwrap();
                continue;
            }
            let pixels = readback_rgba8(&gpu, output.native_texture().unwrap()).unwrap();
            renderer.check_errors().unwrap();
            let mut colors = [0; 4];
            let mut shadow_pixels = 0;
            for (i, &[r, g, b, _]) in pixels.as_chunks::<4>().0.iter().enumerate() {
                let x = i % extent.width as usize;
                let y = i / extent.width as usize;
                if (375..455).contains(&y) && r < 123 && b > r.saturating_add(5) {
                    shadow_pixels += 1;
                }
                if !(105..690).contains(&x) || !(65..325).contains(&y) {
                    continue;
                }
                colors[0] += usize::from(r > g.saturating_add(20) && b > g.saturating_add(5));
                colors[1] += usize::from(g > r.saturating_add(14) && g > b.saturating_add(18));
                colors[2] += usize::from(r > g.saturating_add(36) && r > b.saturating_add(35));
                colors[3] += usize::from(r > 148 && g > 148 && b > 148 && r.abs_diff(b) < 30);
            }
            palette.push(colors);
            shadow_coverage.push(shadow_pixels);
            if let Some(directory) = std::env::var_os("NARA_TEST_VEGETATION_DIR") {
                write_rgba8_png(
                    std::path::PathBuf::from(directory).join(format!("seasons_{name}.png")),
                    extent.width,
                    extent.height,
                    &pixels,
                )
                .unwrap();
            }
        }
        assert_eq!(world.resource::<Assets<MeshAsset>>().len(), mesh_count);
        for (entity, mesh) in meshes.iter().flatten() {
            assert!(Arc::ptr_eq(
                mesh,
                world
                    .get::<Mesh3d>(*entity)
                    .unwrap()
                    .0
                    .inline_asset()
                    .unwrap()
            ));
        }
    }
    println!("Season color counts (pink/green/red/snow): {palette:?}");
    assert!(palette[0][0] > 350);
    assert!(palette[1][1] > 1500);
    assert!(palette[2][2] > 1000);
    assert!(palette[3][3] > palette[1][3] + 250);
    assert!(palette[3][1] < palette[1][1] / 4);
    println!("Ground pixels in cascade shadow by season: {shadow_coverage:?}");
    assert!(shadow_coverage[1] > 2000);
    assert!(shadow_coverage[3] < shadow_coverage[1] / 2);
}

#[test]
fn tree_showcase_lod_triangle_and_silhouette_budgets() {
    use TreeSpecies3d::*;
    for i in 0..=8 {
        let species = [Yamazakura, Momiji, Sugi, Pine, Yamazakura][i / 2];
        let mut p =
            TreeParams::from_species(species, if i == 8 { 1717 } else { 8411 + i as u64 * 137 });
        if i == 8 {
            p.height = 11.35;
            p.trunk_radius = 0.79;
            p.branch_count = 14;
            p.branch_angle_deg = 78.;
            p.gnarliness = 0.93;
            p.leaf_cluster_size = 1.23;
            p.canopy_density = 0.99;
        } else {
            p.branch_levels = 2;
            p.branch_count = if i < 4 { 9 } else { 24 };
            p.leaf_cluster_size *= if i < 4 { 1.28 } else { 1.77 };
        }
        let tree = ProceduralTree3d::generate(&p).unwrap();
        let bark = tree.bark().each_ref().map(|m| m.indices().len() / 3);
        let canopy = tree.canopy().each_ref().map(|m| m.indices().len() / 3);
        let [near, mid, far] = [0, 1, 2].map(|l| bark[l] + canopy[l]);
        let proxy = tree.shadow_proxy.as_ref().unwrap();
        let shadow = proxy.indices().len() / 3;
        eprintln!(
            "{species:?} {} bark {bark:?} canopy {canopy:?} total {near}/{mid}/{far} shadow {shadow}",
            p.seed
        );
        assert!(near > mid && mid > far);
        assert!(
            far <= if i == 8 {
                2500
            } else if i < 4 {
                500
            } else {
                650
            }
        );
        let expected = [
            [13_726, 2739, 477],
            [13_726, 2739, 477],
            [9918, 2739, 477],
            [9918, 2802, 477],
            [25_968, 3936, 612],
            [25_968, 3936, 612],
            [25_968, 3810, 612],
            [25_968, 3810, 612],
            [71_240, 3054, 495],
        ];
        assert_eq!([near, mid, far], expected[i]);
        assert_eq!(shadow, 216);
        let extent = |l: usize| {
            let a = tree.bark()[l].bounds();
            let b = tree.canopy()[l].bounds();
            a.max().max(b.max()) - a.min().min(b.min())
        };
        for size in [
            extent(1),
            extent(2),
            proxy.bounds().max() - proxy.bounds().min(),
        ] {
            let ratio = size / extent(0);
            eprintln!("extent ratio {ratio:?}");
            assert!(
                ratio.is_finite() && ratio.min_element() > 0.75 && ratio.max_element() < 1.25,
                "{species:?} {} {ratio:?}",
                p.seed
            );
        }
        for triangle in proxy.draw_triangles() {
            let [a, b, c] = triangle.map(|j| proxy.positions()[j as usize]);
            assert!((b - a).cross(c - a).length_squared() > 0.0);
        }
    }
}

#[test]
fn yamazakura_shadow_proxy_preserves_each_material_and_vertex_flag() {
    let tree =
        ProceduralTree3d::generate(&TreeParams::from_species(TreeSpecies3d::Yamazakura, 1717))
            .unwrap();
    let proxy = tree.shadow_proxy.unwrap();
    let aux = proxy.aux().unwrap();
    assert_eq!(proxy.submeshes().len(), 3);
    let mut triangles = proxy.draw_triangles();
    for (range, part) in proxy
        .draw_index_ranges()
        .zip([PART_BARK, PART_LEAF, PART_BLOSSOM])
    {
        assert!(!range.is_empty());
        for triangle in triangles.by_ref().take(range.len() / 3) {
            assert!(
                triangle
                    .into_iter()
                    .all(|index| aux[index as usize].part_flags == part)
            );
        }
    }
    assert_eq!(triangles.next(), None);
}

#[test]
fn tree_lod2_keeps_primary_limbs_across_the_full_height_of_a_tall_oak() {
    let tree = ProceduralTree3d::generate(&TreeParams {
        height: 32.,
        branch_count: 32,
        branch_levels: 1,
        ..TreeParams::from_species(TreeSpecies3d::Oak, 42)
    })
    .unwrap();
    let retained: HashSet<_> = tree.bark()[2]
        .aux()
        .unwrap()
        .iter()
        .map(|v| v.cluster_id)
        .collect();
    let heights: Vec<_> = tree
        .skeleton
        .branches
        .iter()
        .filter(|b| b.parent == Some(0) && retained.contains(&b.cluster_id))
        .map(|b| b.base.y)
        .collect();
    assert_eq!(heights.len(), 11);
    assert!(heights[0] < 11. && heights[10] > 27., "{heights:?}");
    assert!(
        heights
            .windows(2)
            .all(|pair| (1.5..2.5).contains(&(pair[1] - pair[0]))),
        "{heights:?}"
    );
}

#[test]
fn generated_tree_shadow_proxies_partition_the_triangle_budget() {
    use nara_render_data_3d::MultiMesh3d;
    let params = TreeParams::from_species(TreeSpecies3d::Yamazakura, 1717);
    let tree = ProceduralTree3d::new(&params).unwrap();
    let lods = tree.lods();
    assert!(MultiMesh3d::valid_shadow_proxy(
        Some(&lods.bark()[0]),
        lods.bark_shadow_proxy()
    ));
    assert!(MultiMesh3d::valid_shadow_proxy(
        Some(&lods.canopy()[0]),
        lods.canopy_shadow_proxy()
    ));
    let combined_tris = lods.shadow_proxy.as_ref().unwrap().indices().len() / 3;
    let bark_tris = lods.bark_shadow_proxy().indices().len() / 3;
    let canopy_tris = lods.canopy_shadow_proxy().indices().len() / 3;
    assert_eq!(bark_tris + canopy_tris, combined_tris);
    assert!(combined_tris <= 256);
}

#[cfg(feature = "render")]
#[test]
fn spawn_grove_attaches_valid_bark_and_canopy_shadow_proxies() {
    use nara_asset::AssetServer;
    use nara_ecs::World;
    use nara_render_data_3d::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};
    use std::sync::Arc;

    let mut world = World::new();
    world.init_resource::<AssetServer>();
    let params = TreeParams::from_species(TreeSpecies3d::Yamazakura, 1717);
    let tree = ProceduralTree3d::new(&params).unwrap();
    let lods = tree.lods();
    let instances = MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default()]).unwrap();
    let grove = tree
        .prepare(&mut world)
        .unwrap()
        .spawn_grove(&mut world, instances, [28.0, 65.0])
        .unwrap();
    let bark = world.get::<MultiMesh3d>(grove.bark).unwrap();
    let canopy = world.get::<MultiMesh3d>(grove.canopy).unwrap();
    assert!(Arc::ptr_eq(
        bark.shadow_proxy
            .as_ref()
            .and_then(|slot| slot.inline_asset())
            .expect("bark shadow proxy"),
        lods.bark_shadow_proxy()
    ));
    assert!(Arc::ptr_eq(
        canopy
            .shadow_proxy
            .as_ref()
            .and_then(|slot| slot.inline_asset())
            .expect("canopy shadow proxy"),
        lods.canopy_shadow_proxy()
    ));
}

#[test]
fn canopy_uv1_y_stays_strictly_above_integer_part_boundary_on_lower_crown() {
    for species in [
        TreeSpecies3d::Yamazakura,
        TreeSpecies3d::Momiji,
        TreeSpecies3d::Sugi,
        TreeSpecies3d::Oak,
        TreeSpecies3d::Pine,
    ] {
        let tree = ProceduralTree3d::generate(&TreeParams::from_species(species, 1717)).unwrap();
        let mut saw_lower_crown = false;
        let mut saw_lower_blossom = false;
        for mesh in tree
            .canopy()
            .iter()
            .chain(std::iter::once(tree.canopy_shadow_proxy()))
            .chain(tree.bark().iter())
        {
            let aux = mesh.aux().unwrap();
            let uv1 = mesh.attributes().tex_coords_1.as_ref().unwrap();
            for (row, uv) in aux.iter().zip(uv1) {
                let frac = uv.y.fract();
                assert!(
                    (0.0624..=0.8126).contains(&frac),
                    "{species:?}: uv1.y={} (fract={frac}) must stay strictly off integer boundary",
                    uv.y
                );
                assert_eq!(uv.y.floor() as u32, row.part_flags);
                // Even worst-case perspective interpolation underflow cannot flip part_flags.
                assert_eq!((uv.y - 0.01).floor() as u32, row.part_flags);
                let decoded_receptive = ((frac - 0.0625) / 0.75).clamp(0.0, 1.0);
                assert!((decoded_receptive - row.accumulation_weight).abs() < 1e-4);
                if row.geo_normal[1] < 0.0 {
                    saw_lower_crown = true;
                    assert_eq!(row.accumulation_weight, 0.0);
                    assert_eq!(decoded_receptive, 0.0);
                    if row.part_flags == PART_BLOSSOM {
                        saw_lower_blossom = true;
                    }
                }
            }
        }
        assert!(saw_lower_crown, "{species:?} should have lower-crown cards");
        if species == TreeSpecies3d::Yamazakura {
            assert!(
                saw_lower_blossom,
                "Yamazakura should have lower-crown blossoms"
            );
        }
    }
}

#[cfg(feature = "render")]
#[test]
fn spawn_and_spawn_grove_configure_default_lod_hysteresis_and_cross_fade_with_opt_out() {
    use nara_asset::AssetServer;
    use nara_ecs::World;
    use nara_render_data_3d::{
        LodGroup3d, LodSettings3d, MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances,
    };
    use nara_scene::spatial::Transform;
    use nara_world_3d::TreeSpawnOptions;

    let mut world = World::new();
    world.init_resource::<AssetServer>();
    let tree =
        ProceduralTree3d::new(&TreeParams::from_species(TreeSpecies3d::Yamazakura, 1717)).unwrap();
    let prepared = tree.prepare(&mut world).unwrap();

    // Default single-tree spawn configures positive hysteresis and screen-door transition width.
    let default_tree = prepared
        .spawn(&mut world, Transform::IDENTITY, TreeSpawnOptions::default())
        .unwrap();
    for entity in [default_tree.bark, default_tree.canopy] {
        let group = world.get::<LodGroup3d>(entity).unwrap();
        let settings = world.get::<LodSettings3d>(entity).unwrap();
        assert!(group.hysteresis > 0.0);
        assert!(settings.transition_width > 0.0);
    }

    // Explicit opt-out via Some(0.0).
    let opt_out = prepared
        .spawn(
            &mut world,
            Transform::IDENTITY,
            TreeSpawnOptions {
                lod_hysteresis: Some(0.0),
                lod_transition_width: Some(0.0),
                ..Default::default()
            },
        )
        .unwrap();
    for entity in [opt_out.bark, opt_out.canopy] {
        assert_eq!(world.get::<LodGroup3d>(entity).unwrap().hysteresis, 0.0);
        assert_eq!(
            world.get::<LodSettings3d>(entity).unwrap().transition_width,
            0.0
        );
    }

    // Instanced grove wires MultiMesh3d hysteresis and cross-fade transition width.
    let instances = MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default()]).unwrap();
    let grove = prepared
        .spawn_grove(&mut world, instances, [38.0, 85.0])
        .unwrap();
    for entity in [grove.bark, grove.canopy] {
        let multi = world.get::<MultiMesh3d>(entity).unwrap();
        assert!(multi.lod_hysteresis > 0.0 && multi.lod_hysteresis < 5.0);
        assert!(multi.lod_transition_width > 0.0 && multi.lod_transition_width <= 23.5);
    }
}
