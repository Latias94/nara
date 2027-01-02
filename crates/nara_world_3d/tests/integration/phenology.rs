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

#[test]
fn canopy_cluster_normals_point_outward_and_preserve_lower_undersides() {
    for species in [
        TreeSpecies3d::Yamazakura,
        TreeSpecies3d::Momiji,
        TreeSpecies3d::Sugi,
        TreeSpecies3d::Oak,
        TreeSpecies3d::Pine,
        TreeSpecies3d::Willow,
    ] {
        let tree = ProceduralTree3d::generate(&TreeParams::from_species(species, 1717)).unwrap();
        let (lo, hi) = tree.skeleton.clusters.iter().fold(
            (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)),
            |(lo, hi), c| {
                let pad = Vec3::splat(c.radius.max(0.15));
                (lo.min(c.center - pad), hi.max(c.center + pad))
            },
        );
        let crown_center = (lo + hi) * 0.5;
        let mesh = &tree.canopy()[0];
        let positions = mesh.positions();
        let normals = mesh.attributes().normals.as_ref().unwrap();
        let tangents = mesh.attributes().tangents.as_ref().unwrap();
        let aux = mesh.aux().unwrap();

        let mut outward_sum = 0.0_f32;
        let mut outward_count = 0usize;
        let mut lower_underside_count = 0usize;
        let mut top_sky_count = 0usize;

        for i in 0..positions.len() {
            assert!(normals[i].is_normalized(), "{species:?} vertex {i}");
            assert!(
                tangents[i].truncate().is_normalized(),
                "{species:?} vertex {i}"
            );
            assert!(
                normals[i].dot(tangents[i].truncate()).abs() < 1e-4,
                "{species:?} vertex {i} normal/tangent orthogonality"
            );
            assert_eq!(tangents[i].w, 1.0, "{species:?} vertex {i} handedness");

            let geo = Vec3::from_array(aux[i].geo_normal);
            assert!(geo.is_normalized(), "{species:?} vertex {i} geo_normal");
            let from_center = positions[i] - crown_center;
            if from_center.length_squared() > 0.25 {
                outward_sum += geo.dot(from_center.normalize());
                outward_count += 1;
            }
            if geo.y < 0.0 {
                lower_underside_count += 1;
                assert_eq!(aux[i].accumulation_weight, 0.0);
            }
            if geo.y > 0.85 && aux[i].accumulation_weight > 0.85 {
                top_sky_count += 1;
            }
        }
        let mean_outward = outward_sum / outward_count.max(1) as f32;
        assert!(
            mean_outward > 0.40,
            "{species:?}: expected outward crown-cluster normals, got mean dot={mean_outward:.3}"
        );
        assert!(
            lower_underside_count > 10,
            "{species:?}: expected preserved lower-crown underside cards, got {lower_underside_count}"
        );
        assert!(
            top_sky_count > 10,
            "{species:?}: expected sunlit top-crown sky normals, got {top_sky_count}"
        );
    }
}

#[test]
fn canopy_vertex_colors_encode_radial_and_crown_depth_ao() {
    for species in [
        TreeSpecies3d::Yamazakura,
        TreeSpecies3d::Momiji,
        TreeSpecies3d::Sugi,
        TreeSpecies3d::Oak,
    ] {
        let tree = ProceduralTree3d::generate(&TreeParams::from_species(species, 1717)).unwrap();
        let (lo, hi) = tree.skeleton.clusters.iter().fold(
            (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)),
            |(lo, hi), c| {
                let pad = Vec3::splat(c.radius.max(0.15));
                (lo.min(c.center - pad), hi.max(c.center + pad))
            },
        );
        let center = (lo + hi) * 0.5;
        let radii = ((hi - lo) * 0.5).max(Vec3::splat(0.25));
        let mesh = &tree.canopy()[0];
        let colors = mesh.attributes().colors.as_ref().unwrap();
        let aux = mesh.aux().unwrap();

        let (mut inner_luma, mut inner_b_minus_r, mut inner_thick, mut inner_n) =
            (0.0_f32, 0.0_f32, 0.0_f32, 0usize);
        let (mut outer_luma, mut outer_b_minus_r, mut outer_thick, mut outer_n) =
            (0.0_f32, 0.0_f32, 0.0_f32, 0usize);

        for (i, &pos) in mesh.positions().iter().enumerate() {
            let c = colors[i];
            assert_eq!(c.w, 1.0, "{species:?} canopy color.w must stay 1.0");
            assert!(
                c.x.is_finite()
                    && c.y.is_finite()
                    && c.z.is_finite()
                    && (0.0..=1.0).contains(&c.x)
                    && (0.0..=1.0).contains(&c.y)
                    && (0.0..=1.0).contains(&c.z)
            );
            let rel = (pos - center) / radii;
            let radial = rel.length();
            let h = ((rel.y + 1.0) * 0.5).clamp(0.0, 1.0);
            let luma = 0.299 * c.x + 0.587 * c.y + 0.114 * c.z;
            if radial < 0.55 && h < 0.45 {
                inner_luma += luma;
                inner_b_minus_r += c.z - c.x;
                inner_thick += aux[i].thickness;
                inner_n += 1;
            } else if radial > 0.78 && h > 0.58 {
                outer_luma += luma;
                outer_b_minus_r += c.z - c.x;
                outer_thick += aux[i].thickness;
                outer_n += 1;
            }
        }
        assert!(
            inner_n > 20 && outer_n > 20,
            "{species:?}: insufficient depth samples inner={inner_n} outer={outer_n}"
        );
        let mean_inner_luma = inner_luma / inner_n as f32;
        let mean_outer_luma = outer_luma / outer_n as f32;
        assert!(
            mean_outer_luma > mean_inner_luma + 0.10,
            "{species:?}: outer crown ({mean_outer_luma:.3}) must be brighter than hollow ({mean_inner_luma:.3})"
        );
        let mean_inner_cool = inner_b_minus_r / inner_n as f32;
        let mean_outer_cool = outer_b_minus_r / outer_n as f32;
        assert!(
            mean_inner_cool > mean_outer_cool + 0.02,
            "{species:?}: hollow must be cooler than warm sunlit crown ({mean_inner_cool:.4} vs {mean_outer_cool:.4})"
        );
        let mean_inner_thick = inner_thick / inner_n as f32;
        let mean_outer_thick = outer_thick / outer_n as f32;
        assert!(
            mean_outer_thick < mean_inner_thick - 0.08,
            "{species:?}: outer shell must be thinner for SSS ({mean_outer_thick:.3} vs {mean_inner_thick:.3})"
        );
    }
}

#[test]
fn trunk_root_flare_widens_smoothly_with_analytic_normals_and_grounded_base() {
    let mut hero = TreeParams::from_species(TreeSpecies3d::Yamazakura, 1717);
    hero.height = 11.35;
    hero.trunk_radius = 0.79;
    hero.branch_count = 14;
    hero.branch_angle_deg = 78.0;
    hero.gnarliness = 0.93;

    for params in [
        hero,
        TreeParams::from_species(TreeSpecies3d::Oak, 42),
        TreeParams::from_species(TreeSpecies3d::Sugi, 91),
        TreeParams::from_species(TreeSpecies3d::Momiji, 84),
    ] {
        let tree = ProceduralTree3d::generate(&params).unwrap();
        let trunk_branch = tree.skeleton.branches[0];
        let mesh = &tree.bark()[0];
        let positions = mesh.positions();
        let normals = mesh.attributes().normals.as_ref().unwrap();
        let tangents = mesh.attributes().tangents.as_ref().unwrap();
        let colors = mesh.attributes().colors.as_ref().unwrap();
        let aux = mesh.aux().unwrap();

        // LOD 0 trunk has tube_sides = 10 (11 verts/ring) and trunk_steps = 12 (13 rings).
        let stride = 11usize;
        let rings = 13usize;
        let mut flare_rings_under_quarter = 0usize;
        let mut base_radii = Vec::new();
        let mut mid_radii = Vec::new();
        let mut flare_normal_y_sum = 0.0_f32;
        let mut flare_normal_count = 0usize;
        let mut base_luma_sum = 0.0_f32;
        let mut mid_luma_sum = 0.0_f32;

        for row in 0..rings {
            let mut ring_y = 0.0_f32;
            for side in 0..stride {
                let idx = row * stride + side;
                assert_eq!(aux[idx].cluster_id, trunk_branch.cluster_id);
                assert_eq!(aux[idx].part_flags, PART_BARK);
                assert!(normals[idx].is_normalized());
                assert!(tangents[idx].truncate().is_normalized());
                assert!(
                    normals[idx].dot(tangents[idx].truncate()).abs() < 1e-4,
                    "{:?} trunk row {row} side {side} normal/tangent orthogonality",
                    params.species
                );
                assert_eq!(tangents[idx].w, 1.0);
                assert_eq!(colors[idx].w, 1.0);

                let p = positions[idx];
                ring_y += p.y;
                let s = row as f32 / (rings - 1) as f32;
                let t = s.powf(1.28);
                let center = trunk_branch.point(t);
                let r = p.distance(center);
                let luma = 0.299 * colors[idx].x + 0.587 * colors[idx].y + 0.114 * colors[idx].z;
                if row == 0 {
                    assert!(
                        p.y.abs() < 1e-5,
                        "{:?} trunk base must stay grounded at y=0, got {}",
                        params.species,
                        p.y
                    );
                    assert_eq!(aux[idx].wind_bend_weight, 0.0);
                    assert_eq!(aux[idx].wind_tip_weight, 0.0);
                    base_radii.push(r);
                    base_luma_sum += luma;
                } else if (1..=3).contains(&row) {
                    flare_normal_y_sum += normals[idx].y;
                    flare_normal_count += 1;
                } else if row == 5 {
                    mid_radii.push(r);
                    mid_luma_sum += luma;
                }
            }
            let mean_y = ring_y / stride as f32;
            if mean_y <= params.height * 0.255 {
                flare_rings_under_quarter += 1;
            }
        }
        assert!(
            flare_rings_under_quarter >= 4,
            "{:?}: expected >= 4 rings across lower 25% flare zone (including base), got {flare_rings_under_quarter}",
            params.species
        );
        let base_mean_r = base_radii.iter().sum::<f32>() / base_radii.len() as f32;
        let mid_mean_r = mid_radii.iter().sum::<f32>() / mid_radii.len() as f32;
        let base_min_r = base_radii.iter().copied().fold(f32::INFINITY, f32::min);
        let base_max_r = base_radii.iter().copied().fold(0.0_f32, f32::max);
        assert!(
            base_mean_r > mid_mean_r * 1.45,
            "{:?}: root flare base ({base_mean_r:.3}) should widen smoothly over mid trunk ({mid_mean_r:.3})",
            params.species
        );
        assert!(
            base_max_r > base_min_r * 1.08,
            "{:?}: buttress lobes should create asymmetric base profile (min={base_min_r:.3}, max={base_max_r:.3})",
            params.species
        );
        let mean_flare_ny = flare_normal_y_sum / flare_normal_count as f32;
        assert!(
            mean_flare_ny > 0.04,
            "{:?}: analytic flare normals should tilt upward, got mean y={mean_flare_ny:.4}",
            params.species
        );
        let base_luma = base_luma_sum / stride as f32;
        let mid_luma = mid_luma_sum / stride as f32;
        assert!(
            base_luma < mid_luma - 0.14,
            "{:?}: soil collar should darken trunk base ({base_luma:.3} vs {mid_luma:.3})",
            params.species
        );
    }
}

#[test]
fn bark_uvs_are_aspect_balanced_and_textures_have_no_horizontal_ring_banding() {
    use TreeSpecies3d::*;
    let mut hero = TreeParams::from_species(Yamazakura, 1717);
    hero.height = 11.35;
    hero.trunk_radius = 0.79;

    let cases: Vec<TreeParams> = std::iter::once(hero)
        .chain(
            [
                Yamazakura, Momiji, Sugi, Oak, Pine, Birch, Willow, Ash, Aspen,
            ]
            .into_iter()
            .map(|species| TreeParams::from_species(species, 141)),
        )
        .collect();

    for params in cases {
        let tree = ProceduralTree3d::generate(&params).unwrap();
        let mesh = &tree.bark()[0];
        let positions = mesh.positions();
        let uv0 = mesh.attributes().tex_coords_0.as_ref().unwrap();
        // LOD 0 trunk first 13 rows x 11 vertices (side 0..=10).
        let stride = 11usize;
        let u_span = uv0[stride - 1].x - uv0[0].x;
        let u_tiles = u_span.round();
        assert!(
            (1.0..=4.0).contains(&u_tiles) && (u_span - u_tiles).abs() < 1e-4,
            "{:?}: expected integer u_tiles in 1..=4, got {u_span}",
            params.species
        );
        // Check world-space UV aspect balance on mid-lower trunk band (rows 3 -> 4).
        let mut ring_perimeter = 0.0_f32;
        for s in 0..(stride - 1) {
            ring_perimeter += positions[3 * stride + s].distance(positions[3 * stride + s + 1]);
        }
        let world_per_u = ring_perimeter / u_span;
        let dv = (uv0[4 * stride].y - uv0[3 * stride].y).abs();
        let world_v = positions[4 * stride].distance(positions[3 * stride]);
        let world_per_v = world_v / dv;
        let aspect = world_per_u / world_per_v;
        assert!(
            (0.45..=2.2).contains(&aspect),
            "{:?} (r={}): bark UV aspect ratio {aspect:.3} out of balanced range",
            params.species,
            params.trunk_radius
        );

        // Verify zero horizontal ring banding in bark_albedo: var(row_means) / var(all_pixels) < 0.18.
        let pixels = tree.bark_albedo.pixels();
        let size = 256usize;
        let mut all_luma = Vec::with_capacity(size * size);
        let mut row_means = Vec::with_capacity(size);
        for y in 0..size {
            let mut sum = 0.0_f64;
            for x in 0..size {
                let off = (y * size + x) * 4;
                let l = 0.2126 * f64::from(pixels[off])
                    + 0.7152 * f64::from(pixels[off + 1])
                    + 0.0722 * f64::from(pixels[off + 2]);
                all_luma.push(l);
                sum += l;
            }
            row_means.push(sum / size as f64);
        }
        let mean_all = all_luma.iter().sum::<f64>() / all_luma.len() as f64;
        let var_all = all_luma
            .iter()
            .map(|&v| (v - mean_all).powi(2))
            .sum::<f64>()
            / all_luma.len() as f64;
        let mean_row = row_means.iter().sum::<f64>() / row_means.len() as f64;
        let var_row = row_means
            .iter()
            .map(|&v| (v - mean_row).powi(2))
            .sum::<f64>()
            / row_means.len() as f64;
        assert!(var_all > 1.0, "{:?}: bark texture is flat", params.species);
        let ratio = var_row / var_all;
        assert!(
            ratio < 0.18,
            "{:?}: horizontal ring banding ratio var(row_means)/var(all) = {ratio:.4} >= 0.18",
            params.species
        );

        // Verify painterly canopy atlas coverage stays in 0.30..=0.52 and mip drift < 0.045.
        let cutoff = 0.42_f32;
        let coverage = |bytes: &[u8]| {
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| f32::from(p[3]) / 255.0 >= cutoff)
                .count() as f32
                / (bytes.len() / 4) as f32
        };
        let base_cov = coverage(tree.canopy_albedo.pixels());
        assert!(
            (0.30..=0.52).contains(&base_cov),
            "{:?}: canopy base alpha coverage {base_cov:.3} outside 0.30..=0.52",
            params.species
        );
        for mip in tree.canopy_albedo.mips().take(6) {
            let drift = (coverage(mip.bytes) - base_cov).abs();
            assert!(
                drift < 0.045,
                "{:?}: mip {:?} coverage drift {drift:.4} >= 0.045",
                params.species,
                mip.extent
            );
        }
    }
}

#[test]
fn sky_dome_bias_preserves_negative_y_sign_and_zero_accumulation_weight() {
    use nara_geometry_gen::{EllipsoidNormalProxy3d, MeshBuilder3d};

    for species in [
        TreeSpecies3d::Oak,
        TreeSpecies3d::Yamazakura,
        TreeSpecies3d::Sugi,
        TreeSpecies3d::Momiji,
    ] {
        let params = TreeParams::from_species(species, 1717);
        let tree = ProceduralTree3d::generate(&params).unwrap();
        let (lo, hi) = tree.skeleton.clusters.iter().fold(
            (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)),
            |(lo, hi), c| {
                let pad = Vec3::splat(c.radius.max(0.15));
                (lo.min(c.center - pad), hi.max(c.center + pad))
            },
        );
        let crown = EllipsoidNormalProxy3d {
            center: (lo + hi) * 0.5,
            radii: ((hi - lo) * 0.5).max(Vec3::splat((params.height * 0.12).max(0.25))),
        };
        let mesh = &tree.canopy()[0];
        let aux = mesh.aux().unwrap();
        let positions = mesh.positions();
        let normals = mesh.attributes().normals.as_ref().unwrap();

        // LOD 0 emits 7 fronds x 6 verts = 42 verts per skeleton cluster in skeleton order.
        let verts_per_cluster = 42usize;
        assert_eq!(
            positions.len(),
            tree.skeleton.clusters.len() * verts_per_cluster
        );
        let mut neg_checked = 0usize;
        let mut pos_lifted = 0usize;
        for (ci, cluster) in tree.skeleton.clusters.iter().enumerate() {
            let start = ci * verts_per_cluster;
            let end = start + verts_per_cluster;
            let mut sub = MeshBuilder3d::new();
            let sub_mesh = nara_asset::model::MeshAsset::new(
                positions[start..end].to_vec(),
                (0..verts_per_cluster as u32).collect(),
                nara_asset::model::MeshAttributes {
                    normals: Some(normals[start..end].to_vec()),
                    ..Default::default()
                },
            )
            .unwrap();
            sub.add_mesh(&sub_mesh, nara_core::Affine3A::IDENTITY, 0)
                .unwrap();
            sub.transfer_normals_from_ellipsoids(
                &[
                    crown,
                    EllipsoidNormalProxy3d {
                        center: cluster.center,
                        radii: Vec3::splat(cluster.radius.max(0.05)),
                    },
                ],
                0.88,
            )
            .unwrap();
            let pre = sub.build().unwrap();
            let pre_normals = pre.attributes().normals.as_ref().unwrap();
            for (local_i, &pre_n) in pre_normals.iter().enumerate() {
                let row = aux[start + local_i];
                if pre_n.y < 0.0 {
                    neg_checked += 1;
                    assert!(
                        row.geo_normal[1] < 0.0,
                        "{species:?} cluster {ci} v{local_i}: negative pre_n.y={} flipped to {}",
                        pre_n.y,
                        row.geo_normal[1]
                    );
                    assert_eq!(
                        row.accumulation_weight, 0.0,
                        "{species:?} cluster {ci} v{local_i}: negative pre_n.y gained non-zero accumulation_weight"
                    );
                } else if pre_n.y > 0.25 && row.geo_normal[1] > pre_n.y + 1e-4 {
                    pos_lifted += 1;
                }
            }
        }
        assert!(neg_checked > 50, "{species:?}: expected negative-Y checks");
        assert!(pos_lifted > 50, "{species:?}: expected upper-dome sky lift");
    }
}

#[test]
fn curved_branches_keep_outward_bishop_normals_and_continuous_parent_uvs() {
    // Include the exact Willow seed-42 extreme hairpin curvature counterexample plus full trees.
    let willow_hairpin = TreeParams {
        branch_count: 1,
        branch_levels: 1,
        branch_angle_deg: 5.0,
        gnarliness: 0.0,
        ..TreeParams::from_species(TreeSpecies3d::Willow, 42)
    };
    let cases = [
        willow_hairpin,
        TreeParams::from_species(TreeSpecies3d::Willow, 42),
        TreeParams::from_species(TreeSpecies3d::Oak, 141),
        TreeParams::from_species(TreeSpecies3d::Yamazakura, 1717),
    ];

    for params in cases {
        let tree = ProceduralTree3d::generate(&params).unwrap();
        let mesh = &tree.bark()[0];
        let positions = mesh.positions();
        let normals = mesh.attributes().normals.as_ref().unwrap();
        let tangents = mesh.attributes().tangents.as_ref().unwrap();
        let uv0 = mesh.attributes().tex_coords_0.as_ref().unwrap();
        let aux = mesh.aux().unwrap();

        // LOD 0: tube_sides = 10 (11 verts/ring), trunk_steps = 12 (13 rings + 2 caps of 11),
        // limb_steps = 6 (7 rings + 1 tip cap of 11).
        let stride = 11usize;
        let mut cursor = 0usize;
        let mut branch_rings: Vec<(usize, usize)> = Vec::new();
        for (bi, branch) in tree.skeleton.branches.iter().enumerate() {
            let is_trunk = branch.parent.is_none();
            let steps = if is_trunk { 12usize } else { 6usize };
            let rings = steps + 1;
            let tube_start = cursor;
            branch_rings.push((tube_start, steps));

            for row in 0..rings {
                let s = row as f32 / steps as f32;
                let t = if is_trunk { s.powf(1.28) } else { s };
                let center = branch.point(t);
                for side in 0..stride {
                    let idx = tube_start + row * stride + side;
                    assert_eq!(aux[idx].cluster_id, branch.cluster_id);
                    let outward = (positions[idx] - center).normalize();
                    let n = normals[idx];
                    let dot = n.dot(outward);
                    assert!(
                        dot > 0.0,
                        "{:?} seed={} branch {bi} row {row} side {side}: inward normal dot={dot:.4}",
                        params.species,
                        params.seed
                    );
                    assert!(n.is_normalized());
                    assert!(tangents[idx].truncate().is_normalized());
                    assert!(n.dot(tangents[idx].truncate()).abs() < 1e-4);
                }
            }

            // Discrete coarse-mesh surface normal check on interior tube rings wherever the 2-row
            // centerline chord still approximates the local tangent (exact parametric normal
            // parity > 0.998 even through 180-degree hairpins is verified in `mesh::tests`).
            if !is_trunk {
                for row in 1..steps {
                    let t_prev = (row - 1) as f32 / steps as f32;
                    let t_next = (row + 1) as f32 / steps as f32;
                    let vel_prev = (branch.span + branch.bend * (2.0 * t_prev)).normalize();
                    let vel_next = (branch.span + branch.bend * (2.0 * t_next)).normalize();
                    if vel_prev.dot(vel_next) < 0.90 {
                        continue;
                    }
                    for side in 1..(stride - 1) {
                        let idx = tube_start + row * stride + side;
                        let du = positions[idx + 1] - positions[idx - 1];
                        let dt = positions[idx + stride] - positions[idx - stride];
                        if let Some(fd_n) = du.cross(dt).try_normalize() {
                            let agreement = normals[idx].dot(fd_n);
                            assert!(
                                agreement > 0.85,
                                "{:?} branch {bi} row {row} side {side}: Bishop analytic vs discrete surface normal dot={agreement:.4} <= 0.85",
                                params.species
                            );
                        }
                    }
                }
            }

            // Verify child branch UV.v starts smoothly at the parent's UV.v at the junction.
            if let Some(parent_idx) = branch.parent {
                let (p_start, p_steps) = branch_rings[parent_idx];
                let p_branch = tree.skeleton.branches[parent_idx];
                let child_v0 = uv0[tube_start].y;
                // Find the closest parent ring pair around branch.base and interpolate parent v.
                let mut best_dist = f32::INFINITY;
                let mut parent_v = 0.0_f32;
                for pr in 0..=p_steps {
                    let s = pr as f32 / p_steps as f32;
                    let pt = if parent_idx == 0 { s.powf(1.28) } else { s };
                    let d = p_branch.point(pt).distance(branch.base);
                    if d < best_dist {
                        best_dist = d;
                        parent_v = uv0[p_start + pr * stride].y;
                    }
                }
                // Nearest ring spacing on trunk/limbs is at most ~1m (~0.74 UV tiles).
                // Allow for coarse ring discretization plus small curvature chord tolerance,
                // while still catching independent random seed_turn jumps.
                let step_uv = p_branch.span.length() / (p_steps as f32 * 1.35) + 0.15;
                assert!(
                    (child_v0 - parent_v).abs() <= step_uv,
                    "{:?} child branch {bi} v0={child_v0:.4} jumped from parent {parent_idx} v={parent_v:.4} (limit {step_uv:.4})",
                    params.species
                );
            }

            let caps = if is_trunk { 2 } else { 1 };
            cursor += rings * stride + caps * (1 + 10);
        }
    }
}

#[test]
fn conifer_seeds_keep_coverage_above_floor_and_all_mips_nonempty() {
    let cutoff = 0.42_f32;
    let coverage = |bytes: &[u8]| {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| f32::from(p[3]) / 255.0 >= cutoff)
            .count() as f32
            / (bytes.len() / 4) as f32
    };
    let covered_count = |bytes: &[u8]| {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| f32::from(p[3]) / 255.0 >= cutoff)
            .count()
    };

    for species in [TreeSpecies3d::Pine, TreeSpecies3d::Sugi] {
        for seed in [141_u64, 1458, 2199, 2931] {
            let tree =
                ProceduralTree3d::generate(&TreeParams::from_species(species, seed)).unwrap();
            let base_cov = coverage(tree.canopy_albedo.pixels());
            assert!(
                (0.31..=0.52).contains(&base_cov),
                "{species:?} seed={seed}: base coverage {base_cov:.4} outside 0.31..=0.52"
            );
            for (mip_idx, mip) in tree.canopy_albedo.mips().enumerate() {
                let count = covered_count(mip.bytes);
                assert!(
                    count >= 1,
                    "{species:?} seed={seed} mip {mip_idx} ({:?}) vanished completely (0 covered texels)",
                    mip.extent
                );
                if mip_idx < 6 {
                    let drift = (coverage(mip.bytes) - base_cov).abs();
                    assert!(
                        drift < 0.045,
                        "{species:?} seed={seed} mip {mip_idx} drift {drift:.4} >= 0.045"
                    );
                }
            }
        }
    }
}
