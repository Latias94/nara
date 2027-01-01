use nara_asset::{
    AssetServer, Assets,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    model::{AlphaMode, MeshAsset},
};
use nara_core::Color;
use nara_world_3d::{ProceduralTree3d, TreeGenerationError, TreeParams, TreeSpecies3d};

#[cfg(feature = "render")]
#[test]
fn prepared_grove_shares_products_and_keeps_per_tree_settings() {
    use std::sync::Arc;

    use nara_core::Vec3;
    use nara_ecs::World;
    use nara_render_3d::{LodGroup3d, MaterialInstanceData3d, Mesh3d};
    use nara_scene::spatial::Transform;
    use nara_world_3d::{TreeSpawnError, TreeSpawnOptions};

    let params = TreeParams::from_species(TreeSpecies3d::Aspen, 13);
    let tree = ProceduralTree3d::new(&params).unwrap();
    let mut world = World::new();
    assert!(matches!(
        tree.prepare(&mut world),
        Err(TreeSpawnError::MissingAssetServer)
    ));
    world.init_resource::<AssetServer>();
    let assets = tree.prepare(&mut world).unwrap();
    assert_eq!(world.resource::<Assets<MeshAsset>>().len(), 6);
    assert_eq!(world.resource::<Assets<ImageAsset>>().len(), 3);
    let first = assets
        .spawn(
            &mut world,
            Transform::default(),
            TreeSpawnOptions::default(),
        )
        .unwrap();
    let coverages = [0.19, 0.08, 0.0];
    let second = assets
        .spawn(
            &mut world,
            Transform::from_translation(Vec3::X * 5.0),
            TreeSpawnOptions {
                wind_phase: Some(2.0),
                wind_amplitude: Some(0.4),
                lod_coverages: Some(coverages),
                trunk_collider: cfg!(feature = "physics"),
                ..Default::default()
            },
        )
        .unwrap();
    for (base, variant) in [(first.bark, second.bark), (first.canopy, second.canopy)] {
        assert!(Arc::ptr_eq(
            world.get::<Mesh3d>(base).unwrap().0.inline_asset().unwrap(),
            world
                .get::<Mesh3d>(variant)
                .unwrap()
                .0
                .inline_asset()
                .unwrap()
        ));
        assert_eq!(world.get::<MaterialInstanceData3d>(base).unwrap().0.x, 0.0);
        let wind = world.get::<MaterialInstanceData3d>(variant).unwrap().0;
        assert_eq!((wind.x, wind.y), (2.0, 0.4));
        let baseline = &world.get::<LodGroup3d>(base).unwrap().levels[0];
        let overridden = &world.get::<LodGroup3d>(variant).unwrap().levels[0];
        assert_eq!(baseline.mesh, overridden.mesh);
        assert!(overridden.max_distance.unwrap() < baseline.max_distance.unwrap());
    }
    assert_eq!(world.resource::<Assets<MeshAsset>>().len(), 6);
    assert_eq!(world.resource::<Assets<ImageAsset>>().len(), 3);
    #[cfg(feature = "physics")]
    {
        use nara_physics3d::{Collider3d, ColliderOffset3d};
        let half_height = params.height * 0.225;
        assert_eq!(
            world.get::<Collider3d>(second.root),
            Some(&Collider3d::CylinderY {
                half_height,
                radius: params.trunk_radius
            })
        );
        assert_eq!(
            world
                .get::<ColliderOffset3d>(second.root)
                .unwrap()
                .0
                .translation,
            Vec3::Y * half_height
        );
        assert!(world.get::<Collider3d>(first.root).is_none());
    }
    assert!(matches!(
        assets.spawn(
            &mut World::new(),
            Transform::default(),
            TreeSpawnOptions::default()
        ),
        Err(TreeSpawnError::WrongWorld)
    ));
}

#[test]
#[cfg(feature = "render")]
fn instanced_grove_shares_records_and_registers_no_additional_products() {
    use nara_core::{Affine3A, Vec3, Vec4};
    use nara_ecs::{ChildOf, World};
    use nara_render_3d::ShaderMaterial3d;
    use nara_render_data_3d::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};
    use nara_world_3d::TreeSpawnError;

    let tree = ProceduralTree3d::new(&TreeParams::from_species(TreeSpecies3d::Pine, 6)).unwrap();
    let mut world = World::new();
    world.init_resource::<AssetServer>();
    let prepared = tree.prepare(&mut world).unwrap();
    let instances = MultiMesh3dInstances::new(vec![MultiMesh3dInstance {
        transform: Affine3A::from_translation(Vec3::X * 3.0),
        color: Vec4::splat(0.8),
        custom: tree.lods().wind_sway_instance(1.0, 0.25, 0.04).0,
        ..Default::default()
    }])
    .unwrap();
    let count = world.entities().len();
    for distances in [[0.0, 40.0], [40.0, 40.0], [20.0, f32::INFINITY]] {
        assert!(matches!(
            prepared.spawn_grove(&mut world, instances.clone(), distances),
            Err(TreeSpawnError::InvalidGroveLodDistances)
        ));
    }
    assert_eq!(world.entities().len(), count);
    assert!(matches!(
        prepared.spawn_grove(&mut World::new(), instances.clone(), [30.0, 60.0]),
        Err(TreeSpawnError::WrongWorld)
    ));

    let grove = prepared
        .spawn_grove(&mut world, instances.clone(), [30.0, 60.0])
        .unwrap();
    let hook = tree.lods().wind_sway_material().unwrap().material_gen();
    for (entity, meshes) in [
        (grove.bark, tree.lods().bark()),
        (grove.canopy, tree.lods().canopy()),
    ] {
        assert_eq!(world.get::<ChildOf>(entity).unwrap().parent(), grove.root);
        let batch = world.get::<MultiMesh3d>(entity).unwrap();
        assert!(std::ptr::eq(
            batch.visible_instances(),
            instances.as_slice()
        ));
        assert!(std::sync::Arc::ptr_eq(
            batch.mesh.inline_asset().unwrap(),
            &meshes[0]
        ));
        assert_eq!(batch.lods.len(), 2);
        for ((level, mesh), distance) in batch.lods.iter().zip(&meshes[1..]).zip([30.0, 60.0]) {
            assert_eq!(level.min_distance, distance);
            assert!(std::sync::Arc::ptr_eq(
                level.mesh.inline_asset().unwrap(),
                mesh
            ));
        }
        assert!(batch.displacement_margin > 0.0);
        assert!(batch.validate().is_ok());
        assert_eq!(
            world
                .get::<ShaderMaterial3d>(entity)
                .unwrap()
                .material_gen(),
            hook
        );
    }
    assert_eq!(world.resource::<Assets<MeshAsset>>().len(), 6);
    assert_eq!(world.resource::<Assets<ImageAsset>>().len(), 3);
}

#[test]
fn species_generate_deterministic_bark_and_canopy_at_three_resolutions() {
    let mut texture_hashes = std::collections::HashSet::new();
    for preset in [
        TreeSpecies3d::Oak,
        TreeSpecies3d::Pine,
        TreeSpecies3d::Ash,
        TreeSpecies3d::Aspen,
        TreeSpecies3d::Yamazakura,
    ] {
        let params = TreeParams::from_species(preset, 42);
        let first = ProceduralTree3d::generate(&params).unwrap();
        let second = ProceduralTree3d::generate(&params).unwrap();
        assert_eq!(first.bark(), second.bark(), "{preset:?} bark");
        assert_eq!(first.canopy(), second.canopy(), "{preset:?} canopy");
        for lods in [first.bark(), first.canopy()] {
            let [near, middle, far] = lods.each_ref().map(|mesh| mesh.indices().len() / 3);
            assert!(near > middle && middle > far && far > 0, "{preset:?}");
            for mesh in lods {
                let normal = mesh.attributes().normals.as_ref().unwrap();
                let tangent = mesh.attributes().tangents.as_ref().unwrap();
                let uv = mesh.attributes().tex_coords_0.as_ref().unwrap();
                for (index, position) in mesh.positions().iter().enumerate() {
                    assert!(position.is_finite() && mesh.bounds().contains(*position));
                    assert!(
                        normal[index].is_normalized() && tangent[index].truncate().is_normalized()
                    );
                    assert!(normal[index].dot(tangent[index].truncate()).abs() < 0.0001);
                    assert!(uv[index].is_finite());
                }
                assert_triangles_have_area(mesh);
            }
        }

        for mesh in first.canopy() {
            let uv = mesh.attributes().tex_coords_0.as_ref().unwrap();
            let tangents = mesh.attributes().tangents.as_ref().unwrap();
            assert!(
                uv.iter()
                    .all(|uv| (0.0..=1.0).contains(&uv.x) && (0.0..=1.0).contains(&uv.y))
            );
            assert!(uv.contains(&nara_core::Vec2::ZERO));
            assert!(uv.contains(&nara_core::Vec2::ONE));
            assert!(
                mesh.attributes()
                    .colors
                    .as_ref()
                    .unwrap()
                    .iter()
                    .all(|color| color.w == 1.0)
            );
            let flutter = mesh.aux().unwrap();
            assert!(flutter.iter().any(|aux| aux.wind_tip_weight > 0.9));
            assert!(flutter.iter().any(|aux| aux.wind_tip_weight < 0.6));
            for triangle in triangles(mesh) {
                let [a, b, c] = triangle.map(|index| uv[index]);
                let handedness = (b - a).perp_dot(c - a).signum();
                assert!(handedness > 0.0);
                for index in triangle {
                    assert_eq!(tangents[index].w, handedness, "{preset:?}");
                }
            }
        }

        let another_seed = ProceduralTree3d::generate(&TreeParams { seed: 43, ..params }).unwrap();
        assert_ne!(first.canopy()[0], another_seed.canopy()[0], "{preset:?}");
        for (first, second, other_seed, space) in [
            (
                &first.bark_albedo,
                &second.bark_albedo,
                &another_seed.bark_albedo,
                ImageColorSpace::Srgb,
            ),
            (
                &first.bark_normal,
                &second.bark_normal,
                &another_seed.bark_normal,
                ImageColorSpace::Linear,
            ),
            (
                &first.canopy_albedo,
                &second.canopy_albedo,
                &another_seed.canopy_albedo,
                ImageColorSpace::Srgb,
            ),
        ] {
            assert_eq!(first.content_hash(), second.content_hash(), "{preset:?}");
            assert_ne!(
                first.content_hash(),
                other_seed.content_hash(),
                "{preset:?}"
            );
            assert!(texture_hashes.insert(first.content_hash()));
            assert_eq!(first.extent(), ImageExtent::new(256, 256));
            assert_eq!(first.format(), ImageFormat::Rgba8);
            assert_eq!(first.color_space(), space);
            assert_eq!(first.mip_level_count(), 9);
        }
        let descriptor = first.canopy_material_asset().descriptor();
        assert!(descriptor.double_sided);
        let AlphaMode::Mask { cutoff } = descriptor.alpha_mode else {
            panic!("{preset:?} canopy must use alpha masking");
        };
        let coverage = |bytes: &[u8]| {
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| f32::from(p[3]) / 255.0 >= cutoff)
                .count() as f32
                / (bytes.len() / 4) as f32
        };
        let base = coverage(first.canopy_albedo.pixels());
        assert!(
            (0.07..0.67).contains(&base),
            "{preset:?} base coverage={base}"
        );
        for mip in first.canopy_albedo.mips().take(6) {
            assert!(
                (coverage(mip.bytes) - base).abs() < 0.045,
                "{preset:?} mip {:?}",
                mip.extent
            );
        }
        let normals = first.bark_normal.pixels();
        assert!(
            normals
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[0].abs_diff(128) > 16 || p[1].abs_diff(128) > 16)
        );
        assert!(normals.as_chunks::<4>().0.iter().all(|p| {
            let xyz =
                nara_core::Vec3::new(p[0].into(), p[1].into(), p[2].into()) * (2.0 / 255.0) - 1.0;
            (xyz.length_squared() - 1.0).abs() < 0.016 && xyz.z > 0.0 && p[3] == 255
        }));
    }
}

fn triangles(mesh: &MeshAsset) -> impl Iterator<Item = [usize; 3]> + '_ {
    let mut indices = mesh.indices().iter();
    std::iter::from_fn(move || {
        Some([
            indices.next()? as usize,
            indices.next()? as usize,
            indices.next()? as usize,
        ])
    })
}

fn assert_triangles_have_area(mesh: &MeshAsset) {
    for (index, triangle) in triangles(mesh).enumerate() {
        let [a, b, c] = triangle.map(|vertex| mesh.positions()[vertex]);
        assert!(
            (b - a).cross(c - a).length_squared() > 0.0,
            "triangle {index}"
        );
    }
}

#[test]
fn tall_thin_oak_keeps_only_non_degenerate_triangles() {
    let tree = ProceduralTree3d::generate(&TreeParams {
        height: 128.0,
        trunk_radius: 0.01,
        trunk_taper: 0.98,
        branch_count: 32,
        branch_levels: 3,
        gnarliness: 1.0,
        ..TreeParams::from_species(TreeSpecies3d::Oak, 0)
    })
    .unwrap();
    for lods in [tree.bark(), tree.canopy()] {
        let [near, middle, far] = lods.each_ref().map(|mesh| mesh.indices().len());
        assert!(near > middle && middle > far && far > 0);
        for mesh in lods {
            assert_triangles_have_area(mesh);
        }
    }
}

#[test]
fn rejects_invalid_tree_parameters_and_preserves_lod_order_at_minimal_detail() {
    let oak = TreeParams::from_species(TreeSpecies3d::Oak, 42);
    for invalid in [
        TreeParams {
            height: f32::NAN,
            ..oak.clone()
        },
        TreeParams {
            trunk_radius: 0.0,
            ..oak.clone()
        },
        TreeParams {
            trunk_taper: 1.0,
            ..oak.clone()
        },
        TreeParams {
            branch_levels: 4,
            ..oak.clone()
        },
        TreeParams {
            branch_count: 0,
            ..oak.clone()
        },
        TreeParams {
            branch_angle_deg: -1.0,
            ..oak.clone()
        },
        TreeParams {
            gnarliness: f32::INFINITY,
            ..oak.clone()
        },
        TreeParams {
            canopy_density: 1.1,
            ..oak.clone()
        },
        TreeParams {
            leaf_cluster_size: 0.0,
            ..oak.clone()
        },
        TreeParams {
            leaf_tip_color: Color::rgb(f32::NAN, 0.0, 0.0),
            ..oak.clone()
        },
    ] {
        assert!(matches!(
            ProceduralTree3d::generate(&invalid),
            Err(TreeGenerationError::InvalidParameter { .. })
        ));
    }
    let sparse = ProceduralTree3d::generate(&TreeParams {
        branch_levels: 1,
        branch_count: 1,
        canopy_density: 0.02,
        ..oak
    })
    .unwrap();
    for lods in [sparse.bark(), sparse.canopy()] {
        let [near, middle, far] = lods.each_ref().map(|mesh| mesh.indices().len());
        assert!(near > middle && middle > far && far > 0);
    }
}

#[cfg(any(unix, windows))]
#[test]
fn tree_glb_round_trips_textured_pbr_materials_through_baozi() {
    use nara_asset::{
        AssetMeta, AssetSourcePath, ImportContext,
        model::{Material3dAsset, ModelAsset},
    };

    let tree =
        ProceduralTree3d::generate(&TreeParams::from_species(TreeSpecies3d::Aspen, 37)).unwrap();
    let bytes = tree.export_glb().unwrap();
    // Extract the three embedded stored-DEFLATE PNGs (decoded and CRC-checked by Baozi below)
    // and assert lossless RGBA8 pixel parity without coupling to `nara_render_core`'s encoder.
    let embedded_pngs: Vec<(u32, u32, Vec<u8>)> = bytes
        .windows(8)
        .enumerate()
        .filter(|(_, window)| *window == b"\x89PNG\r\n\x1a\n")
        .map(|(start, _)| decode_stored_rgba8_png(&bytes[start..]))
        .collect();
    assert_eq!(embedded_pngs.len(), 3);
    for image in [&tree.bark_albedo, &tree.canopy_albedo, &tree.bark_normal] {
        let extent = image.extent();
        assert!(embedded_pngs.iter().any(|(width, height, rgba)| {
            (*width, *height) == (extent.width, extent.height) && rgba.as_slice() == image.pixels()
        }));
    }
    let path = AssetSourcePath::new("assets/aspen.glb").unwrap();
    let meta = AssetMeta::from_ron(
        r#"(id: "036d94a6-5967-11ed-aebe-0242ac120002", importer: "nara.baozi", settings: ())"#,
    )
    .unwrap();
    let context = ImportContext::new(&meta, "test").with_source_path(&path);
    let bundle = nara_import_baozi::import_with_report(&bytes, &context)
        .unwrap()
        .bundle;
    let model = ModelAsset::from_cooked(&bundle.primary().bytes).unwrap();
    assert_eq!(
        model
            .nodes()
            .iter()
            .map(|node| node.primitives.len())
            .sum::<usize>(),
        2
    );
    for (name, source, material_asset, albedo, normal) in [
        (
            "Bark",
            &tree.bark()[0],
            tree.bark_material_asset(),
            &tree.bark_albedo,
            Some(&tree.bark_normal),
        ),
        (
            "Canopy",
            &tree.canopy()[0],
            tree.canopy_material_asset(),
            &tree.canopy_albedo,
            None,
        ),
    ] {
        let node = model.nodes().iter().find(|node| node.name == name).unwrap();
        let primitive = &node.primitives[0];
        let imported = MeshAsset::from_cooked(&bundle.get(primitive.mesh).unwrap().bytes).unwrap();
        assert_eq!(imported.positions(), source.positions(), "{name}");
        assert!(
            imported.indices().iter().eq(source.indices().iter()),
            "{name}"
        );
        let attrs = imported.attributes();
        let original = source.attributes();
        assert_eq!(attrs.tex_coords_0, original.tex_coords_0, "{name}");
        assert_eq!(attrs.tex_coords_1, original.tex_coords_1, "{name}");
        assert_eq!(attrs.colors, original.colors, "{name}");
        assert!(
            attrs
                .normals
                .as_ref()
                .unwrap()
                .iter()
                .zip(original.normals.as_ref().unwrap())
                .all(|(a, b)| a.abs_diff_eq(*b, 1e-6)),
            "{name}"
        );

        let product = primitive.material.unwrap();
        let material = Material3dAsset::from_cooked(&bundle.get(product).unwrap().bytes).unwrap();
        let mut actual = material.descriptor().clone();
        let mut expected = material_asset.descriptor().clone();
        for (actual, expected, image) in [
            (
                actual.base_color_texture.take(),
                expected.base_color_texture.take(),
                Some(albedo),
            ),
            (
                actual.normal_texture.take(),
                expected.normal_texture.take(),
                normal,
            ),
        ] {
            match (actual, expected, image) {
                (Some(actual), Some(expected), Some(image)) => {
                    assert_eq!(actual.sampler, expected.sampler, "{name}");
                    assert_eq!(actual.uv_set, expected.uv_set, "{name}");
                    let imported = ImageAsset::from_cooked(
                        &bundle
                            .get(actual.texture.product_ref().unwrap())
                            .unwrap()
                            .bytes,
                    )
                    .unwrap();
                    assert_eq!(imported.extent(), image.extent());
                    assert_eq!(imported.color_space(), image.color_space());
                    assert_eq!(imported.mip_level_count(), image.mip_level_count());
                }
                (None, None, None) => {}
                _ => panic!("{name} material lost a texture mapping"),
            }
        }
        assert_eq!(actual, expected, "{name} material factors");
    }
}

#[cfg(any(unix, windows))]
fn decode_stored_rgba8_png(png: &[u8]) -> (u32, u32, Vec<u8>) {
    let mut rest = &png[8..];
    let mut dims = None;
    let mut zlib = Vec::new();
    while !rest.is_empty() {
        let len = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
        let kind = &rest[4..8];
        let data = &rest[8..8 + len];
        rest = &rest[12 + len..];
        match kind {
            b"IHDR" => {
                assert_eq!(&data[8..13], &[8, 6, 0, 0, 0], "expected RGBA8 PNG");
                dims = Some((
                    u32::from_be_bytes(data[..4].try_into().unwrap()),
                    u32::from_be_bytes(data[4..8].try_into().unwrap()),
                ));
            }
            b"IDAT" => zlib.extend_from_slice(data),
            b"IEND" => break,
            _ => {}
        }
    }
    let (width, height) = dims.expect("missing IHDR chunk");
    assert_eq!(&zlib[..2], &[0x78, 0x01], "expected stored zlib stream");
    let mut stream = &zlib[2..zlib.len() - 4];
    let mut raw = Vec::new();
    while !stream.is_empty() {
        let final_block = stream[0];
        let len = u16::from_le_bytes(stream[1..3].try_into().unwrap());
        assert_eq!(!len, u16::from_le_bytes(stream[3..5].try_into().unwrap()));
        raw.extend_from_slice(&stream[5..5 + usize::from(len)]);
        stream = &stream[5 + usize::from(len)..];
        if final_block == 1 {
            break;
        }
    }
    let stride = width as usize * 4;
    let mut rgba = Vec::with_capacity(stride * height as usize);
    for row in raw.chunks_exact(stride + 1) {
        assert_eq!(row[0], 0, "expected PNG filter None");
        rgba.extend_from_slice(&row[1..]);
    }
    (width, height, rgba)
}

#[test]
fn lod_groups_resolve_their_generated_meshes_through_the_asset_server() {
    let oak = TreeParams::from_species(TreeSpecies3d::Oak, 42);
    let tree = ProceduralTree3d::generate(&oak).unwrap();
    let mut world = nara_ecs::World::new();
    world.init_resource::<AssetServer>();
    world.init_resource::<nara_asset::AssetStates>();
    world.init_resource::<nara_asset::AssetEvents>();
    tree.register_lod_meshes(&mut world).unwrap();
    let (bark, canopy) = tree.to_lod_groups([0.4, 0.15, 0.0]).unwrap();
    assert_eq!(bark.levels.len(), 3);
    assert_eq!(canopy.levels.len(), 3);
    for (group, source) in [(&bark, tree.bark()), (&canopy, tree.canopy())] {
        assert!(group.levels[0].max_distance.unwrap() < group.levels[1].max_distance.unwrap());
        assert_eq!(group.levels[2].max_distance, None);
        for (level, mesh) in group.levels.iter().zip(source) {
            let resolved = nara_asset::AssetResolver::resolve(&world, Some(&level.mesh));
            assert_eq!(resolved.value, Some(mesh.as_ref()));
        }
    }
    let regenerated = ProceduralTree3d::generate(&oak).unwrap();
    assert_eq!(
        regenerated.to_lod_groups([0.4, 0.15, 0.0]).unwrap(),
        (bark.clone(), canopy)
    );
    tree.register_lod_assets(&mut world).unwrap();
    let bark_descriptor = tree.bark_material_asset().descriptor();
    let canopy_descriptor = tree.canopy_material_asset().descriptor();
    let products = [
        bark_descriptor.base_color_texture.as_ref(),
        bark_descriptor.normal_texture.as_ref(),
        canopy_descriptor.base_color_texture.as_ref(),
    ];
    let handles = products.map(|texture| {
        let product = texture.unwrap().texture.product_ref().unwrap();
        let slot = nara_asset::AssetSlot::<ImageAsset>::Product(product);
        let resolved = nara_asset::AssetResolver::resolve(&world, Some(&slot));
        assert!(
            resolved.value.is_some(),
            "tree texture must resolve under AssetStates"
        );
        resolved.handle.unwrap()
    });
    for (handle, image) in
        handles
            .into_iter()
            .zip([&tree.bark_albedo, &tree.bark_normal, &tree.canopy_albedo])
    {
        assert_eq!(
            world.resource::<Assets<ImageAsset>>().get(handle),
            Some(image.as_ref())
        );
    }
    let revisions =
        handles.map(|handle| world.resource::<Assets<ImageAsset>>().slot_revision(handle));
    regenerated.register_lod_assets(&mut world).unwrap();
    assert_eq!(
        handles.map(|handle| world.resource::<Assets<ImageAsset>>().slot_revision(handle)),
        revisions
    );
    let revised = ProceduralTree3d::generate(&TreeParams {
        height: 10.0,
        ..oak
    })
    .unwrap();
    assert_ne!(
        revised.to_lod_groups([0.4, 0.15, 0.0]).unwrap().0.levels[0].mesh,
        bark.levels[0].mesh
    );

    // Bare AssetServer-only world path must preserve pre-existing server-anonymous handles.
    let mut bare = nara_ecs::World::new();
    bare.init_resource::<AssetServer>();
    bare.init_resource::<Assets<u32>>();
    let anon = bare
        .resource_mut::<AssetServer>()
        .reserve_anonymous::<u32>()
        .unwrap();
    bare.resource_mut::<Assets<u32>>().insert(anon, 77);
    tree.register_lod_assets(&mut bare).unwrap();
    assert_eq!(bare.resource::<Assets<u32>>().get(anon), Some(&77));
    assert_eq!(
        bare.resource::<AssetServer>().get_handle::<u32>(anon.id()),
        Some(anon)
    );
}

#[test]
fn lod_groups_reject_invalid_coverage_and_accept_a_finite_far_cutoff() {
    let tree =
        ProceduralTree3d::generate(&TreeParams::from_species(TreeSpecies3d::Oak, 42)).unwrap();
    for coverage in [
        [0.5, 0.5, 0.0],
        [0.2, 0.5, 0.0],
        [0.5, 0.2, 0.3],
        [0.5, 0.0, 0.0],
        [0.5, 0.2, -0.1],
        [1.1, 0.5, 0.0],
        [f32::INFINITY, 0.2, 0.0],
        [0.5, f32::NAN, 0.0],
        [0.5, 0.2, f32::from_bits(1)],
    ] {
        assert!(
            matches!(
                tree.to_lod_groups(coverage),
                Err(TreeGenerationError::InvalidScreenCoverage)
            ),
            "{coverage:?}"
        );
    }
    let (bark, canopy) = tree.to_lod_groups([1.0, 0.4, 0.1]).unwrap();
    for group in [bark, canopy] {
        let distances: Vec<_> = group
            .levels
            .iter()
            .map(|band| band.max_distance.unwrap())
            .collect();
        assert!(distances.windows(2).all(|pair| pair[0] < pair[1]));
    }
}

#[cfg(feature = "render")]
#[test]
fn tree_wind_material_reuses_the_shipping_vertex_hook() {
    let tree =
        ProceduralTree3d::generate(&TreeParams::from_species(TreeSpecies3d::Pine, 8)).unwrap();
    let source = ProceduralTree3d::wind_sway_shader().unwrap();
    assert!(source.compiled().hooks().vertex_displace);
    #[cfg(feature = "shader-reflect")]
    {
        let cooked =
            nara_render_3d::Shader3dAsset::from_cooked(&source.encode_cooked().unwrap()).unwrap();
        assert!(cooked.compiled().hooks().vertex_displace);
        assert_eq!(source.compiled().digest(), cooked.compiled().digest());
    }
    let material = tree.wind_sway_material().unwrap();
    assert_eq!(
        material.material_gen(),
        tree.wind_sway_material().unwrap().material_gen()
    );
}

#[cfg(all(feature = "render", not(target_family = "wasm")))]
mod gpu {
    use std::{f32::consts::FRAC_PI_4, sync::Arc, time::Duration};

    use nara_app::{App, VirtualTime};
    use nara_asset::{
        AssetPlugin, AssetProductRef, AssetServer, Assets,
        image::ImageAsset,
        model::{AlphaMode, Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes},
    };
    use nara_core::{Color, Vec2, Vec3};
    use nara_ecs::{Entity, World};
    use nara_render_3d::{
        AmbientLight, Camera, CameraProjection, DirectionalLight, Gpu3dPass, Mesh3d, MsaaSamples,
        NotShadowCaster, ProjectedLightMask, Render3dCorePlugin, RenderFeature3d,
        RenderFeature3dPrepare, ShaderMaterial3d, ShadowConfig3d, StandardMaterial,
    };
    use nara_render_core::{
        Extent2d, ExtractedView, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration,
        RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId,
        ViewLoadOp, ViewportRect,
        gpu::{
            GpuContext, PooledTextureDescriptor, RenderReport, Renderer, WgpuImageOutput,
            WgpuRenderError, post_process::HdrSettings,
        },
    };
    use nara_render_data::RenderLayers;
    use nara_render_data_3d::MaterialInstanceData3d;
    use nara_render_host::write_rgba8_png;
    use nara_scene::WorldWind3d;
    use nara_scene::spatial::{GlobalTransform, SpatialPlugin, Transform};
    use nara_world_3d::{
        FoliageField3d, FoliageField3dSource, GeneratedTreeLods, Heightfield3dAsset,
        InteractorShape3d, ProceduralTree3d, Terrain3d, Terrain3dSource, TreeParams, TreeSpecies3d,
        World3dPlugin, WorldInteractor3d, WorldInteractorState3d, install_world_3d_features,
    };

    const SUN_POSITION: Vec3 = Vec3::new(3.0, 9.0, 5.0);

    struct Capture {
        gpu: GpuContext,
        renderer: Renderer,
        generation: RenderFrameSourceGeneration,
        next_frame: u64,
        extent: Extent2d,
        stride: u32,
        readback: wgpu::Buffer,
    }

    impl Capture {
        fn new(width: u32, height: u32) -> Self {
            Self::with_features(width, height, |_| {})
        }

        fn with_features(width: u32, height: u32, extra: impl FnOnce(&mut Gpu3dPass)) -> Self {
            let gpu = GpuContext::request(
                wgpu::Instance::new(
                    wgpu::InstanceDescriptor::new_without_display_handle_from_env(),
                ),
                None,
            )
            .expect("native WGPU adapter");
            let adapter = gpu.adapter().get_info();
            eprintln!(
                "{} {:?} ({})",
                adapter.name, adapter.backend, adapter.driver_info
            );
            if std::env::var("WGPU_BACKEND").as_deref() == Ok("vulkan") {
                assert_eq!(
                    adapter.backend,
                    if cfg!(target_os = "macos") {
                        wgpu::Backend::Metal
                    } else {
                        wgpu::Backend::Vulkan
                    }
                );
            }
            let mut renderer = Renderer::new(gpu.clone());
            let mut pass = Gpu3dPass::default();
            install_world_3d_features(&mut pass);
            extra(&mut pass);
            renderer
                .passes_mut()
                .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
                .unwrap();
            let extent = Extent2d::new(width, height).unwrap();
            let stride = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
            let readback = gpu.device().create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_foliage_tree_test_readback"),
                size: u64::from(stride) * u64::from(height),
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            Self {
                gpu,
                renderer,
                generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
                next_frame: 0,
                extent,
                stride,
                readback,
            }
        }

        fn image(&self) -> RenderImagePacket {
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), self.extent).unwrap()
        }

        fn draw(
            &mut self,
            world: &World,
            images: &[RenderImagePacket],
            views: &[ExtractedView],
        ) -> (Vec<Vec<[u8; 4]>>, RenderReport) {
            let mut extracted = ExtractedViews::default();
            for view in views {
                extracted.push(*view);
            }
            // A large atlas can consume several staging budgets. Keep simulation time
            // fixed, but submit a fresh frame for each chunk before reading any image.
            let mut attempts = 0;
            let output = loop {
                attempts += 1;
                let mut builder =
                    RenderFrameBuilder::new(self.generation, self.next_frame, &extracted);
                self.next_frame += 1;
                for &image in images {
                    builder.add_image(image);
                }
                let output = self
                    .renderer
                    .render_frame(world, &builder.build().unwrap(), &[])
                    .unwrap();
                self.renderer.check_errors().unwrap();
                if !self.renderer.has_deferred_image_uploads() {
                    break output;
                }
                assert!(
                    attempts < 16,
                    "image uploads still deferred after {attempts} frames"
                );
            };
            let pixels = images
                .iter()
                .map(|image| {
                    self.read_pixels(
                        &output
                            .images
                            .iter()
                            .find(|(packet, _)| packet.image() == image.image())
                            .expect("missing render target after image uploads completed")
                            .1,
                    )
                })
                .collect();
            self.renderer.check_errors().unwrap();
            (pixels, output.report)
        }

        fn read_pixels(&self, output: &WgpuImageOutput) -> Vec<[u8; 4]> {
            let mut encoder = self
                .gpu
                .device()
                .create_command_encoder(&Default::default());
            encoder.copy_texture_to_buffer(
                output.native_texture().unwrap().as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        bytes_per_row: Some(self.stride),
                        ..Default::default()
                    },
                },
                wgpu::Extent3d {
                    width: self.extent.width,
                    height: self.extent.height,
                    depth_or_array_layers: 1,
                },
            );
            let submission = self.gpu.queue().submit([encoder.finish()]);
            let (send, receive) = std::sync::mpsc::channel();
            let slice = self.readback.slice(..);
            slice.map_async(wgpu::MapMode::Read, move |result| {
                send.send(result).unwrap()
            });
            let timeout = Duration::from_secs(10);
            self.gpu
                .device()
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(submission),
                    timeout: Some(timeout),
                })
                .unwrap();
            receive.recv_timeout(timeout).unwrap().unwrap();
            let bytes = slice.get_mapped_range().unwrap();
            let pixels = bytes
                .chunks_exact(self.stride as usize)
                .flat_map(|row| {
                    bytemuck::cast_slice::<u8, [u8; 4]>(&row[..self.extent.width as usize * 4])
                        .iter()
                        .copied()
                })
                .collect();
            drop(bytes);
            self.readback.unmap();
            pixels
        }
    }

    fn scene() -> World {
        let mut world = World::new();
        populate_scene(&mut world);
        world
    }

    fn populate_scene(world: &mut World) {
        world.init_resource::<VirtualTime>();
        world.spawn((
            AmbientLight {
                color: Color::WHITE,
                intensity: 0.72,
            },
            RenderLayers::ALL,
        ));
        world.spawn((
            DirectionalLight {
                color: Color::rgb(1.0, 0.92, 0.79),
                intensity: 2.0,
                shadows_enabled: false,
            },
            GlobalTransform::from_transform(
                Transform::from_translation(SUN_POSITION)
                    .try_looking_at(Vec3::ZERO, Vec3::Y)
                    .unwrap(),
            ),
            RenderLayers::ALL,
        ));
    }

    fn view(
        image: RenderImagePacket,
        camera: Entity,
        viewport: ViewportRect,
        eye: Vec3,
        focus: Vec3,
        projection: CameraProjection,
    ) -> ExtractedView {
        let pose = Transform::from_translation(eye)
            .try_looking_at(focus, Vec3::Y)
            .unwrap();
        ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: camera,
            target: RenderTarget::Image(image.image()),
            order: 0,
            viewport,
            mapping: projection
                .view_mapping(pose.affine().into(), viewport)
                .unwrap()
                .into(),
            load: ViewLoadOp::Clear(Color::rgb(0.024, 0.032, 0.052)),
        }
    }

    fn orthographic(viewport_height: f32) -> CameraProjection {
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: viewport_height,
            near: 0.1,
            far: 100.0,
        }
    }

    fn green([r, g, b, _]: [u8; 4]) -> bool {
        g > r.saturating_add(13) && g > b.saturating_add(26)
    }

    fn brown([r, g, b, _]: [u8; 4]) -> bool {
        r > g.saturating_add(23) && g > b.saturating_add(9)
    }

    fn rectangle(
        view: &ExtractedView,
        pixels: &[[u8; 4]],
        width: u32,
        a: Vec3,
        b: Vec3,
    ) -> Vec<[u8; 4]> {
        let projection = view.mapping_3d().unwrap().world_to_clip_matrix();
        let pixel = |world| {
            let ndc = projection.project_point3(world);
            Vec2::new(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5)
                * Vec2::new(
                    view.viewport.physical_width as f32,
                    view.viewport.physical_height as f32,
                )
        };
        let start = pixel(a).min(pixel(b)).ceil().as_uvec2();
        let end = pixel(a).max(pixel(b)).floor().as_uvec2();
        (start.y..end.y)
            .flat_map(|y| &pixels[(y * width + start.x) as usize..(y * width + end.x) as usize])
            .copied()
            .collect()
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn grass_follows_elevation_slope_and_splats_and_animates_without_new_resources() {
        let mut capture = Capture::new(384, 256);
        let mut world = scene();
        let size = Vec2::splat(32.0);
        let samples = 65;
        let weights: Vec<_> = (0..samples)
            .flat_map(|z| {
                let weight = if z < 35 {
                    [0, 190, 0, 0]
                } else {
                    [255, 0, 0, 0]
                };
                std::iter::repeat_n(weight, samples)
            })
            .collect();
        let source = Heightfield3dAsset::from_fn(samples, samples, size, 2.0, |x, _| {
            ((x + 3.0) * 0.5).clamp(0.0, 1.0) - 0.4
        })
        .unwrap();
        let field = Arc::new(source.clone().with_splat_weights(weights).unwrap());
        let mut terrain = Terrain3d::new(Arc::clone(&field));
        for layer in &mut terrain.settings.layers {
            layer.base_color = Color::rgb(0.33, 0.155, 0.065);
            layer.uv_scale = 0.2;
        }
        let mut grass = FoliageField3d::new(field);
        grass.settings.max_blades = 200_000;
        grass.settings.splat_channel = Some(1);
        // Keep the meadow's blades visible after resolving this wide, low-resolution view.
        grass.settings.spacing = 0.21;
        grass.settings.blade_width = 0.11;
        let transform = Transform::from_translation(Vec3::new(0.4, 0.2, 0.0));
        let world_from_local = GlobalTransform::from_transform(transform);
        let landscape = world
            .spawn((terrain, grass, transform, world_from_local))
            .id();
        let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
        let image = capture.image();
        let viewport = ViewportRect::from_extent(capture.extent).unwrap();
        let view = view(
            image,
            camera,
            viewport,
            Vec3::new(0.0, 16.0, 10.0),
            Vec3::new(0.0, 0.7, 0.0),
            orthographic(18.0),
        );

        for samples in [MsaaSamples::Off, MsaaSamples::X4] {
            world
                .get_mut::<Camera>(camera)
                .unwrap()
                .pbr_mut()
                .unwrap()
                .msaa = samples;
            world.resource_mut::<VirtualTime>().elapsed = Duration::ZERO;
            let (mut initial, _) = capture.draw(&world, &[image], &[view]);
            let initial = initial.pop().unwrap();
            save_capture(
                match samples {
                    MsaaSamples::Off => "grass-off",
                    _ => "grass-x4",
                },
                capture.extent,
                &initial,
            );
            let sample = |a, b| {
                rectangle(
                    &view,
                    &initial,
                    384,
                    world_from_local.transform_point(a),
                    world_from_local.transform_point(b),
                )
            };
            let upland = sample(Vec3::new(2.0, 1.2, -8.0), Vec3::new(9.0, 1.2, -2.0));
            let submerged = sample(Vec3::new(-10.0, -0.8, -8.0), Vec3::new(-4.0, -0.8, -2.0));
            let bare = sample(Vec3::new(2.0, 1.2, 3.5), Vec3::new(9.0, 1.2, 7.0));
            // Sample above the elevation cutoff and beyond the reach of blades rooted on the flat.
            let steep = sample(Vec3::new(-1.95, 0.25, -8.0), Vec3::new(-1.6, 0.6, -3.0));
            let lush = upland.iter().copied().filter(|&pixel| green(pixel)).count();
            assert!(
                lush > upland.len() / 16,
                "{samples:?}: {lush} grass pixels out of {}",
                upland.len()
            );
            assert!(upland.iter().copied().filter(|&pixel| brown(pixel)).count() > 300);
            for (label, region) in [
                ("submerged", submerged),
                ("splat mask", bare),
                ("steep", steep),
            ] {
                assert!(!region.is_empty());
                let grass = region.iter().copied().filter(|&pixel| green(pixel)).count();
                assert_eq!(grass, 0, "{samples:?}: grass in {label}");
                assert!(
                    region.iter().copied().filter(|&pixel| brown(pixel)).count() > region.len() / 2
                );
            }

            for frame in 0..8 {
                world.resource_mut::<VirtualTime>().elapsed =
                    Duration::from_millis(160 * (frame + 1));
                let (images, report) = capture.draw(&world, &[image], &[view]);
                assert_eq!(
                    report.work.created_buffer_calls, 0,
                    "{samples:?} frame {frame}: {:?}",
                    report.work
                );
                assert_eq!(
                    report.work.created_texture_calls, 0,
                    "{samples:?} frame {frame}: {:?}",
                    report.work
                );
                if frame == 7 {
                    let changed = initial
                        .iter()
                        .zip(&images[0])
                        .filter(|(a, b)| (green(**a) || green(**b)) && a[1].abs_diff(b[1]) > 12)
                        .count();
                    assert!(
                        changed > 600,
                        "{samples:?}: wind changed {changed} grass pixels"
                    );
                }
            }
        }

        // Replacing the splat revision removes all instances from a previously populated slot.
        world
            .get_mut::<FoliageField3d>(landscape)
            .unwrap()
            .heightfield = Arc::new(source);
        let (images, _) = capture.draw(&world, &[image], &[view]);
        assert!(!images[0].iter().copied().any(green));
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn view_visibility_excludes_terrain_and_foliage_on_only_one_camera() {
        let mut capture = Capture::new(160, 120);
        let mut world = scene();
        let field = Arc::new(Heightfield3dAsset::flat(9, 9, Vec2::splat(20.0), 1.0).unwrap());
        let terrain = world.spawn(Terrain3d::new(field.clone())).id();
        let grass = world.spawn(FoliageField3d::new(field)).id();
        let cameras = [(); 2].map(|_| world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id());
        let images = [capture.image(), capture.image()];
        let views = [0, 1].map(|i| {
            view(
                images[i],
                cameras[i],
                ViewportRect::from_extent(capture.extent).unwrap(),
                Vec3::new(0.0, 7.0, 9.0),
                Vec3::ZERO,
                orthographic(11.0),
            )
        });
        for hidden in [terrain, grass] {
            world
                .entity_mut(cameras[1])
                .insert(nara_render_3d::CameraEntityExclusions3d([hidden].into()));
            let (pixels, _) = capture.draw(&world, &images, &views);
            assert!(
                pixels[0]
                    .iter()
                    .zip(&pixels[1])
                    .filter(|(a, b)| a != b)
                    .count()
                    > 100
            );
        }
    }
    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn grass_keeps_distinct_view_buffers_across_split_views_and_destinations() {
        let mut capture = Capture::new(320, 192);
        let mut world = scene();
        let field = Arc::new(Heightfield3dAsset::flat(9, 9, Vec2::splat(20.0), 1.0).unwrap());
        let original = FoliageField3d::new(field);
        let mut red_grass = original.clone();
        let rose = Color::rgb(0.65, 0.025, 0.11);
        red_grass.settings.root_color = rose;
        red_grass.settings.tip_color = rose;
        red_grass.settings.dry_tip_color = rose;
        red_grass.settings.subsurface_color = rose;
        let green_layer = RenderLayers::layer(0);
        let red_layer = RenderLayers::layer(1);
        world.spawn((original, green_layer));
        world.spawn((red_grass, red_layer));
        let green_camera = world
            .spawn((
                HdrSettings::linear(),
                Camera::pbr_3d().with_render_layers(green_layer),
            ))
            .id();
        let red_camera = world
            .spawn((
                HdrSettings::linear(),
                Camera::pbr_3d().with_render_layers(red_layer),
            ))
            .id();
        let split = capture.image();
        let other = capture.image();
        let mut views = [
            view(
                split,
                green_camera,
                ViewportRect::new(0, 0, 160, 192).unwrap(),
                Vec3::new(0.0, 7.0, 9.0),
                Vec3::ZERO,
                orthographic(11.0),
            ),
            view(
                split,
                red_camera,
                ViewportRect::new(160, 0, 160, 192).unwrap(),
                Vec3::new(2.0, 9.0, 4.0),
                Vec3::ZERO,
                orthographic(11.0),
            ),
            view(
                other,
                green_camera,
                ViewportRect::from_extent(capture.extent).unwrap(),
                Vec3::new(7.0, 10.0, 2.0),
                Vec3::ZERO,
                orthographic(14.0),
            ),
        ];
        for v in &mut views {
            v.view_layers = world
                .get::<Camera>(v.camera_entity)
                .unwrap()
                .render_layers
                .mask();
        }
        views[1].order = 1;
        views[1].load = ViewLoadOp::ClearViewport(views[1].load.clear_color().unwrap());
        let (images, _) = capture.draw(&world, &[split, other], &views);
        let mut grass = 0;
        let mut rose = 0;
        for row in images[0].as_chunks::<320>().0.iter() {
            grass += row[..160]
                .iter()
                .copied()
                .filter(|&pixel| green(pixel))
                .count();
            rose += row[160..]
                .iter()
                .filter(|&&[r, g, b, _]| r > g.saturating_add(45) && r > b.saturating_add(36))
                .count();
        }
        assert!(
            grass > 1_000 && rose > 1_000,
            "split screen green={grass}, red={rose}"
        );
        assert!(
            images[1]
                .iter()
                .copied()
                .filter(|&pixel| green(pixel))
                .count()
                > 1_000
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn grass_roots_follow_the_coarse_clipmap_morph() {
        let mut capture = Capture::new(768, 288);
        let mut world = scene();
        // Ring 2 covers x=24..32 near z=0. At x=28 the source is 4m high, but the
        // vertex is halfway through its morph toward the zero-height next ring.
        let field = Arc::new(
            Heightfield3dAsset::from_fn(129, 129, Vec2::splat(128.0), 1.0, |x, _| {
                if x.rem_euclid(8.0) == 4.0 { 4.0 } else { 0.0 }
            })
            .unwrap(),
        );
        let mut terrain = Terrain3d::new(Arc::clone(&field));
        terrain.settings.ring_grid_resolution = 16;
        terrain.settings.lod_rings = 2;
        for layer in &mut terrain.settings.layers {
            layer.base_color = Color::rgb(0.33, 0.155, 0.065);
        }
        let mut grass = FoliageField3d::new(field);
        grass.settings.min_elevation = 1.18;
        grass.settings.spacing = 0.13;
        grass.settings.blade_width = 0.13;
        grass.settings.wind_strength = 0.0;
        let ground = world.spawn((terrain.clone(), grass)).id();
        let camera = world
            .spawn((
                HdrSettings::linear(),
                Camera::pbr_3d(),
                GlobalTransform::from_transform(Transform::from_translation(Vec3::new(
                    1.25, 24.0, 5.25,
                ))),
            ))
            .id();
        let image = capture.image();
        let view = view(
            image,
            camera,
            ViewportRect::from_extent(capture.extent).unwrap(),
            Vec3::new(1.25, 24.0, 5.25),
            Vec3::new(1.25, 0.0, 1.25),
            orthographic(29.0),
        );
        let grass_count = |pixels: &[[u8; 4]], min_x, max_x| {
            rectangle(
                &view,
                pixels,
                768,
                Vec3::new(min_x, 1.25, -6.0),
                Vec3::new(max_x, 1.25, 6.0),
            )
            .into_iter()
            .filter(|&pixel| green(pixel))
            .count()
        };
        let (paired, _) = capture.draw(&world, &[image], &[view]);
        let raised = grass_count(&paired[0], 26.5, 26.9);
        let below_cutoff = grass_count(&paired[0], 25.4, 26.0);
        assert!(
            raised > 20,
            "grass on the raised clipmap triangle: {raised}"
        );
        assert_eq!(below_cutoff, 0, "grass below the morphed elevation cutoff");

        // Keep the rendered terrain in place and switch the grass to source sampling.
        world.entity_mut(ground).remove::<Terrain3d>();
        let terrain = world.spawn(terrain).id();
        let (standalone, _) = capture.draw(&world, &[image], &[view]);
        assert_eq!(grass_count(&standalone[0], 26.5, 26.9), 0);

        world.get_mut::<FoliageField3d>(ground).unwrap().terrain = Some(terrain);
        let (linked, _) = capture.draw(&world, &[image], &[view]);
        assert_eq!(grass_count(&linked[0], 26.5, 26.9), raised);
        assert_eq!(grass_count(&linked[0], 25.4, 26.0), below_cutoff);
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn saturated_grass_emits_the_same_subset_across_frames_and_views() {
        let mut capture = Capture::new(256, 192);
        let mut world = scene();
        let field = Arc::new(Heightfield3dAsset::flat(9, 9, Vec2::splat(16.0), 1.0).unwrap());
        let mut grass = FoliageField3d::new(field);
        grass.settings.max_blades = 32;
        grass.settings.spacing = 0.15;
        grass.settings.blade_width = 0.13;
        let field = world.spawn(grass).id();
        let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
        let image = capture.image();
        let other = capture.image();
        let viewport = ViewportRect::from_extent(capture.extent).unwrap();
        let pose = [Vec3::new(0.0, 5.0, 8.0), Vec3::new(0.0, 0.8, 0.0)];
        let front = view(
            image,
            camera,
            viewport,
            pose[0],
            pose[1],
            orthographic(11.0),
        );
        let side = view(
            other,
            camera,
            viewport,
            Vec3::new(7.0, 8.0, 1.0),
            Vec3::ZERO,
            orthographic(8.0),
        );
        let (frames, _) = capture.draw(&world, &[image], &[front]);
        let reference = &frames[0];
        let selected = reference
            .iter()
            .copied()
            .filter(|&pixel| green(pixel))
            .count();
        assert!(selected > 75, "only {selected} grass pixels at capacity 32");
        for _ in 0..8 {
            let (frames, _) = capture.draw(&world, &[other, image], &[side, front]);
            assert!(
                frames[1] == *reference,
                "a stationary view selected different blades"
            );
        }
        world
            .get_mut::<FoliageField3d>(field)
            .unwrap()
            .settings
            .max_blades = 8_192;
        let (frames, _) = capture.draw(&world, &[image], &[front]);
        let uncapped = frames[0]
            .iter()
            .copied()
            .filter(|&pixel| green(pixel))
            .count();
        assert!(
            uncapped > selected * 4,
            "capacity test needs more than 32 eligible blades"
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn centimeter_grass_grid_renders_at_large_world_coordinates() {
        let mut capture = Capture::new(256, 192);
        let mut world = scene();
        let field = Arc::new(Heightfield3dAsset::flat(9, 9, Vec2::splat(1.9), 0.5).unwrap());
        let mut grass = FoliageField3d::new(field);
        grass.settings.view_distance = 3.5;
        grass.settings.spacing = 0.01;
        grass.settings.blade_width = 0.006;
        grass.settings.blade_height_min = 0.055;
        grass.settings.blade_height_max = 0.10;
        let field = world.spawn(grass).id();
        let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
        let image = capture.image();
        let viewport = ViewportRect::from_extent(capture.extent).unwrap();
        let counts = [0.0, 42_000.0].map(|x| {
            let translation = Vec3::X * x;
            let eye = translation + Vec3::new(0.0, 1.9, 1.4);
            world
                .entity_mut(field)
                .insert(GlobalTransform::from_transform(
                    Transform::from_translation(translation),
                ));
            world
                .entity_mut(camera)
                .insert(GlobalTransform::from_transform(
                    Transform::from_translation(eye),
                ));
            let view = view(
                image,
                camera,
                viewport,
                eye,
                translation + Vec3::Y * 0.53,
                orthographic(1.2),
            );
            let (frames, _) = capture.draw(&world, &[image], &[view]);
            frames[0]
                .iter()
                .copied()
                .filter(|&pixel| green(pixel))
                .count()
        });
        assert!(
            counts[0] > 5_000 && counts[1] > 5_000,
            "near and far green coverage {counts:?}"
        );
        assert!(
            counts[0].abs_diff(counts[1]) < counts[0] / 5,
            "near and far green coverage {counts:?}"
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn grass_scan_draws_above_half_a_million_without_reallocating() {
        let mut capture = Capture::new(256, 256);
        let mut world = scene();
        let field = Arc::new(Heightfield3dAsset::flat(9, 9, Vec2::splat(210.), 1.).unwrap());
        let mut grass = FoliageField3d::new(field)
            .with_spacing(0.1)
            .with_view_distance(100.)
            .with_lod_distance(99.)
            .with_max_blades(524_288)
            .with_cast_shadows(false);
        grass.settings.wind_strength = 0.;
        let field = world.spawn(grass).id();
        let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
        let image = capture.image();
        let view = view(
            image,
            camera,
            ViewportRect::from_extent(capture.extent).unwrap(),
            Vec3::new(0., 12., 0.5),
            Vec3::ZERO,
            orthographic(204.),
        );
        let (previous, _) = capture.draw(&world, &[image], &[view]);
        world
            .get_mut::<FoliageField3d>(field)
            .unwrap()
            .settings
            .max_blades = u32::MAX;
        let (dense, _) = capture.draw(&world, &[image], &[view]);
        let (steady, report) = capture.draw(&world, &[image], &[view]);
        assert!(dense[0].iter().copied().any(green));
        assert!(
            previous[0] != dense[0],
            "the larger scan must emit additional visible blades"
        );
        assert!(steady == dense);
        assert_no_gpu_allocations(&report);
        save_capture("grass-large-scan", capture.extent, &dense[0]);
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn grass_slots_shrink_and_expire_after_sustained_underuse() {
        let mut capture = Capture::new(96, 64);
        let mut world = scene();
        let field = Arc::new(Heightfield3dAsset::flat(9, 9, Vec2::splat(10.0), 1.0).unwrap());
        let mut grass = FoliageField3d::new(field);
        grass.settings.max_blades = 4_096;
        let field = world.spawn(grass).id();
        let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
        let image = capture.image();
        let view = view(
            image,
            camera,
            ViewportRect::from_extent(capture.extent).unwrap(),
            Vec3::new(0.0, 5.0, 8.0),
            Vec3::ZERO,
            orthographic(8.0),
        );
        let (initial, _) = capture.draw(&world, &[image], &[view]);
        assert!(initial[0].iter().copied().any(green));
        let mut buffers = |world: &World| {
            capture
                .draw(world, &[image], &[view])
                .1
                .work
                .created_buffer_calls
        };
        assert_eq!(buffers(&world), 0);
        world
            .get_mut::<FoliageField3d>(field)
            .unwrap()
            .settings
            .max_blades = 32;
        for _ in 0..nara_world_3d::GpuRetentionPolicy::FOLIAGE.shrink_grace_submissions {
            assert_eq!(buffers(&world), 0);
        }
        assert_eq!(
            buffers(&world),
            1,
            "replace only the oversized blade buffer"
        );
        assert_eq!(buffers(&world), 0);
        world
            .get_mut::<FoliageField3d>(field)
            .unwrap()
            .settings
            .enabled = false;
        let idle = nara_world_3d::GpuRetentionPolicy::FOLIAGE.evict_idle_submissions;
        // Returning on the last grace submission must still reuse all slots.
        for _ in 1..idle {
            assert_eq!(buffers(&world), 0);
        }
        world
            .get_mut::<FoliageField3d>(field)
            .unwrap()
            .settings
            .enabled = true;
        assert_eq!(buffers(&world), 0);
        world
            .get_mut::<FoliageField3d>(field)
            .unwrap()
            .settings
            .enabled = false;
        for _ in 0..idle {
            assert_eq!(buffers(&world), 0);
        }
        world
            .get_mut::<FoliageField3d>(field)
            .unwrap()
            .settings
            .enabled = true;
        assert!(buffers(&world) >= 3, "rebuild the expired slot on return");
        assert_eq!(buffers(&world), 0);
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn viewless_submissions_age_grass_motion_and_slots_once_per_batch() {
        let mut capture = Capture::new(96, 64);
        let mut world = scene();
        let field = Arc::new(Heightfield3dAsset::flat(2, 2, Vec2::splat(8.0), 1.0).unwrap());
        let mut grass = FoliageField3d::new(field);
        grass.settings.max_blades = 1024;
        world.spawn(grass);
        let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
        let image = capture.image();
        let view = view(
            image,
            camera,
            ViewportRect::from_extent(capture.extent).unwrap(),
            Vec3::new(0.0, 5.0, 8.0),
            Vec3::ZERO,
            orthographic(8.0),
        );
        let (initial, _) = capture.draw(&world, &[image], &[view]);
        assert!(initial[0].iter().copied().any(green));
        assert_no_gpu_allocations(&capture.draw(&world, &[image], &[view]).1);

        let menu_image = capture.image();
        let draw_menu = |capture: &mut Capture, submissions| {
            let views = ExtractedViews::default();
            let mut builder =
                RenderFrameBuilder::new(capture.generation, capture.next_frame, &views);
            capture.next_frame += 1;
            builder.add_image(image);
            builder.add_image(menu_image);
            let menu = builder.build().unwrap();
            for _ in 0..submissions {
                let output = capture.renderer.render_frame(&world, &menu, &[]).unwrap();
                assert_eq!(output.images.len(), 2);
                drop(capture.read_pixels(&output.images[0].1));
            }
        };

        // Resuming 3D can recreate the renderer's instance buffer even with resident foliage.
        draw_menu(&mut capture, 1);
        let (_, resumed) = capture.draw(&world, &[image], &[view]);
        let resume_buffers = resumed.work.created_buffer_calls;

        draw_menu(
            &mut capture,
            nara_world_3d::GpuRetentionPolicy::FOLIAGE.evict_idle_submissions - 1,
        );
        let (_, retained) = capture.draw(&world, &[image], &[view]);
        assert_eq!(retained.work.created_buffer_calls, resume_buffers);

        draw_menu(
            &mut capture,
            nara_world_3d::GpuRetentionPolicy::FOLIAGE.evict_idle_submissions,
        );
        let (restored, recreated) = capture.draw(&world, &[image], &[view]);
        assert_eq!(restored, initial);
        assert!(
            recreated.work.created_buffer_calls >= resume_buffers + 5,
            "expected to rebuild the interactor buffer, scan scratch, and three slot buffers: {:?}",
            recreated.work
        );
        assert_no_gpu_allocations(&capture.draw(&world, &[image], &[view]).1);
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn procedural_oak_renders_distinct_bark_and_canopy() {
        let tree =
            ProceduralTree3d::generate(&TreeParams::from_species(TreeSpecies3d::Oak, 42)).unwrap();
        let mut capture = Capture::new(384, 256);
        let mut world = scene();
        register_tree_assets(&mut world, &tree);
        let canopy_mesh = Mesh3d::from_mesh(Arc::clone(&tree.canopy()[0]));
        world.spawn((
            Mesh3d::from_mesh(Arc::clone(&tree.bark()[0])),
            tree.bark_material(),
        ));
        let canopy = world.spawn((canopy_mesh, tree.canopy_material())).id();
        let camera = world
            .spawn((
                Camera {
                    pipeline: nara_render_data::CameraPipeline::Pbr3d(
                        nara_render_data::Pbr3dCameraConfig {
                            msaa: MsaaSamples::X4,
                            ..Default::default()
                        },
                    ),

                    ..Camera::pbr_3d()
                },
                HdrSettings::linear(),
            ))
            .id();
        let image = capture.image();
        let viewport = ViewportRect::from_extent(capture.extent).unwrap();
        let view = view(
            image,
            camera,
            viewport,
            Vec3::new(10.0, 6.5, 13.0),
            Vec3::new(0.0, 4.7, 0.0),
            CameraProjection::Perspective {
                fov_y: FRAC_PI_4,
                near: 0.1,
                far: Some(100.0),
            },
        );
        let (images, _) = capture.draw(&world, &[image], &[view]);
        save_capture("oak", capture.extent, &images[0]);
        let foliage = images[0]
            .iter()
            .copied()
            .filter(|&pixel| green(pixel))
            .count();
        let trunk = images[0]
            .iter()
            .copied()
            .filter(|&pixel| brown(pixel))
            .count();
        assert!(
            foliage > 3_000 && trunk > 300,
            "canopy pixels={foliage}, bark pixels={trunk}"
        );
        let mut opaque = tree.canopy_material_asset().descriptor().clone();
        opaque.alpha_mode = AlphaMode::Opaque;
        world
            .entity_mut(canopy)
            .insert(StandardMaterial::from_asset(Arc::new(
                Material3dAsset::new(opaque).unwrap(),
            )));
        let (solid, _) = capture.draw(&world, &[image], &[view]);
        let holes = images[0]
            .iter()
            .zip(&solid[0])
            .filter(|(masked, opaque)| !green(**masked) && green(**opaque))
            .count();
        assert!(holes > 800, "only {holes} visible alpha cutouts");
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn world_wind_moves_neighboring_blades_and_repeats_without_allocations() {
        let mut capture = Capture::new(512, 288);
        let mut world = scene();
        let field = Arc::new(Heightfield3dAsset::flat(2, 2, Vec2::new(0.70, 0.65), 1.0).unwrap());
        let mut grass = FoliageField3d::new(field);
        grass.settings.max_blades = 1;
        grass.settings.spacing = 0.35;
        grass.settings.blade_width = 0.28;
        grass.settings.blade_height_min = 1.15;
        grass.settings.blade_height_max = 1.15;
        grass.settings.wind_strength = 0.58;
        let green_color = Color::rgb(0.025, 0.33, 0.02);
        grass.settings.root_color = green_color;
        grass.settings.tip_color = green_color;
        grass.settings.dry_tip_color = green_color;
        let patches = [-1.35, 0.0, 1.35];
        let fields = patches.map(|x| {
            let pose = GlobalTransform::from_transform(Transform::from_xyz(x, 0.0, 0.0));
            world.spawn((grass.clone(), pose)).id()
        });
        let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
        let image = capture.image();
        let view = view(
            image,
            camera,
            ViewportRect::from_extent(capture.extent).unwrap(),
            Vec3::new(0.0, 1.52, 6.0),
            Vec3::new(0.0, 1.52, 0.0),
            orthographic(3.2),
        );
        let wind = WorldWind3d {
            direction: Vec2::X,
            speed: 4.0,
            gust_strength: 0.75,
            gust_frequency: 0.5,
            noise_scale: 8.0,
            turbulence: 0.7,
        };
        let wind_entity = world.spawn(WorldWind3d { speed: 0.0, ..wind }).id();
        let (still, _) = capture.draw(&world, &[image], &[view]);
        save_capture("grass-world-wind-rest", capture.extent, &still[0]);
        let centerline = |pixels: &[[u8; 4]], center: f32, height: f32| {
            let pixels_per_meter = 288.0 / 3.2;
            let bounds =
                [center - 0.65, center + 0.65].map(|x| (256.0 + pixels_per_meter * x) as usize);
            let rows = pixels
                .as_chunks::<512>()
                .0
                .iter()
                .map(|row| &row[bounds[0]..bounds[1]]);
            let contains_blade = |row: &[[u8; 4]]| row.iter().copied().any(green);
            let tip = rows.clone().position(contains_blade).unwrap();
            let base = rows.clone().rposition(contains_blade).unwrap();
            let sample = base - ((base - tip) as f32 * height).round() as usize;
            let (mut sum, mut count) = (0, 0);
            for row in rows.skip(sample - 3).take(7) {
                let xs = row.iter().enumerate().filter(|(_, p)| green(**p));
                for (x, _) in xs {
                    sum += x + bounds[0];
                    count += 1;
                }
            }
            assert!(
                count > 3,
                "only {count} blade pixels at {center}, height={height}"
            );
            (sum as f32 / count as f32 - 256.0) / pixels_per_meter
        };
        let height = 2.0_f32 / 3.0;
        let roots = patches.map(|x| centerline(&still[0], x, 0.03));
        let rest = patches.map(|x| centerline(&still[0], x, height));
        *world.get_mut::<WorldWind3d>(wind_entity).unwrap() = wind;
        let mut snapshots = Vec::new();
        for time in [0.0, 0.41, 2.0] {
            world.resource_mut::<VirtualTime>().elapsed = Duration::from_secs_f32(time);
            let (frames, report) = capture.draw(&world, &[image], &[view]);
            assert_no_gpu_allocations(&report);
            let pixels = &frames[0];
            let mut shifts = [0.0; 3];
            for (i, x) in patches.into_iter().enumerate() {
                let velocity = wind.sample_wind(Vec2::new(roots[i], 0.0), time);
                let expected = height
                    * height
                    * grass.settings.blade_height_min
                    * grass.settings.wind_strength
                    * velocity.x
                    / (2.0 + velocity.length());
                shifts[i] = centerline(pixels, x, height) - rest[i];
                assert!(
                    (shifts[i] - expected).abs() < 0.07,
                    "blade {i} at {time}: expected {expected:.3} m, got {:.3} m",
                    shifts[i]
                );
            }
            assert!(
                shifts.iter().filter(|&&shift| shift > 0.10).count() >= 2,
                "{shifts:?}"
            );
            snapshots.push(frames.into_iter().next().unwrap());
        }
        let changed = |a: &[[u8; 4]], b: &[[u8; 4]]| {
            a.iter()
                .zip(b)
                .filter(|(a, b)| green(**a) != green(**b))
                .count()
        };
        assert!(changed(&snapshots[0], &snapshots[1]) > 120);
        assert!(changed(&snapshots[0], &snapshots[2]) <= 2);
        save_capture("grass-world-wind", capture.extent, &snapshots[1]);

        for entity in fields {
            let mut grass = world.get_mut::<FoliageField3d>(entity).unwrap();
            grass.settings.use_world_wind = false;
            grass.settings.wind_direction = -Vec2::X;
            grass.settings.wind_gust_scale = 0.0;
        }
        world.resource_mut::<VirtualTime>().elapsed = Duration::ZERO;
        let (local, report) = capture.draw(&world, &[image], &[view]);
        assert_no_gpu_allocations(&report);
        for (x, still) in patches.into_iter().zip(rest) {
            assert!(centerline(&local[0], x, height) < still - 0.09);
        }
    }

    fn assert_no_gpu_allocations(report: &RenderReport) {
        assert_eq!(report.work.created_buffer_calls, 0, "{:?}", report.work);
        assert_eq!(report.work.created_texture_calls, 0, "{:?}", report.work);
        assert_eq!(
            report.work.created_geometry_bind_group_calls, 0,
            "{:?}",
            report.work
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn authored_terrain_and_foliage_share_heightfield_gpu_uploads() {
        let mut app = App::new();
        app.add_plugins((
            AssetPlugin,
            SpatialPlugin,
            Render3dCorePlugin,
            World3dPlugin,
        ))
        .unwrap();
        let world = app.world_mut().unwrap();
        populate_scene(world);
        let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
        let product =
            AssetProductRef::primary("0193f990-1111-7000-8000-000000000001".parse().unwrap());
        let handle = world
            .resource_mut::<AssetServer>()
            .reserve_product::<Heightfield3dAsset>(product)
            .unwrap();
        let field = |height| Heightfield3dAsset::flat(9, 9, Vec2::splat(10.0), height).unwrap();
        world
            .resource_mut::<Assets<Heightfield3dAsset>>()
            .insert(handle, field(1.0));
        let terrain = world
            .spawn(Terrain3dSource {
                heightfield: Some(product),
                settings: nara_render_data_3d::TerrainSettings3d {
                    ring_grid_resolution: 16,
                    ..Default::default()
                },
            })
            .id();
        let foliage = [0, 1].map(|seed| {
            world
                .spawn(FoliageField3dSource {
                    heightfield: Some(product),
                    settings: nara_render_data_3d::FoliageSettings3d {
                        max_blades: 1024,
                        seed,
                        ..Default::default()
                    },
                })
                .id()
        });
        app.update().unwrap();
        for entity in foliage {
            app.world_mut()
                .unwrap()
                .get_mut::<FoliageField3d>(entity)
                .unwrap()
                .terrain = Some(terrain);
        }

        let mut capture = Capture::new(64, 64);
        let image = capture.image();
        let view = view(
            image,
            camera,
            ViewportRect::from_extent(image.extent()).unwrap(),
            Vec3::new(4.0, 7.0, 4.0),
            Vec3::Y,
            orthographic(9.0),
        );
        for _ in 0..4 {
            let (frames, _) = capture.draw(app.world(), &[image], &[view]);
            assert!(
                frames[0].iter().copied().any(green),
                "expected visible foliage"
            );
        }
        let mut source = app
            .world_mut()
            .unwrap()
            .get_mut::<FoliageField3dSource>(foliage[0])
            .unwrap();
        source.settings.seed = 42;
        source.settings.tip_color = Color::rgb(0.15, 0.42, 0.07);
        app.update().unwrap();
        assert_eq!(
            app.world()
                .get::<FoliageField3d>(foliage[0])
                .unwrap()
                .terrain,
            Some(terrain)
        );
        let (_, appearance) = capture.draw(app.world(), &[image], &[view]);
        assert_eq!(
            appearance.work.created_buffer_calls, 0,
            "{:?}",
            appearance.work
        );

        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<Heightfield3dAsset>>()
            .insert(handle, field(1.2));
        app.update().unwrap();
        for entity in foliage {
            assert_eq!(
                app.world().get::<FoliageField3d>(entity).unwrap().terrain,
                Some(terrain)
            );
        }
        let (frames, replacement) = capture.draw(app.world(), &[image], &[view]);
        assert!(
            frames[0].iter().copied().any(green),
            "expected foliage on the revised terrain"
        );
        assert_eq!(
            replacement.work.created_buffer_calls, 1,
            "{:?}",
            replacement.work
        );

        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(terrain)
            .unwrap()
            .scale
            .x = 0.0;
        app.update().unwrap();
        let (fallback, _) = capture.draw(app.world(), &[image], &[view]);
        assert!(fallback[0].iter().copied().any(green));
        save_capture(
            "foliage-invalid-terrain-fallback",
            capture.extent,
            &fallback[0],
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn sphere_and_capsule_trample_grass_and_leave_recovering_footprints() {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, SpatialPlugin, Render3dCorePlugin))
            .unwrap();
        #[cfg(feature = "physics")]
        app.add_plugins(nara_physics3d::Physics3dPlugin).unwrap();
        app.add_plugins(World3dPlugin).unwrap();
        let world = app.world_mut().unwrap();
        populate_scene(world);
        let mut capture = Capture::new(560, 288);
        let map = Arc::new(Heightfield3dAsset::flat(2, 2, Vec2::new(2.6, 1.3), 1.0).unwrap());
        let mut grass = FoliageField3d::new(map);
        grass.settings.spacing = 0.135;
        grass.settings.wind_strength = 0.0;
        grass.settings.blade_width = 0.082;
        grass.settings.blade_height_min = 0.95;
        grass.settings.blade_height_max = 1.10;
        for x in [-1.6, 1.6] {
            world.spawn((grass.clone(), Transform::from_xyz(x, 0.0, 0.0)));
        }
        let eye = Vec3::new(0.0, 2.7, 7.0);
        let focus = Vec3::new(0.0, 1.45, 0.0);
        let camera = world
            .spawn((
                HdrSettings::linear(),
                Camera::pbr_3d(),
                Transform::from_translation(eye)
                    .try_looking_at(focus, Vec3::Y)
                    .unwrap(),
            ))
            .id();
        let shapes = [
            InteractorShape3d::Sphere { radius: 0.40 },
            InteractorShape3d::Capsule {
                half_height: 0.54,
                radius: 0.20,
                axis: Vec3::Z,
            },
        ];
        let interactors = shapes.map(|shape| {
            world
                .spawn((
                    WorldInteractor3d {
                        shape,
                        radius_falloff: 0.52,
                        ..Default::default()
                    },
                    Transform::from_xyz(8.0, 1.35, 0.0),
                ))
                .id()
        });
        let image = capture.image();
        let camera_view = view(
            image,
            camera,
            ViewportRect::from_extent(capture.extent).unwrap(),
            eye,
            focus,
            orthographic(3.6),
        );
        let step = |app: &mut App, n| {
            for _ in 0..n {
                app.update_with_delta(Duration::from_millis(50)).unwrap();
            }
        };
        step(&mut app, 1);
        let (still, _) = capture.draw(app.world(), &[image], &[camera_view]);
        let band = |pixels: &[[u8; 4]]| {
            [-1.6, 1.6].map(|x| {
                rectangle(
                    &camera_view,
                    pixels,
                    560,
                    Vec3::new(x - 0.42, 1.65, 0.0),
                    Vec3::new(x + 0.42, 2.11, 0.0),
                )
                .into_iter()
                .filter(|&p| green(p))
                .count()
            })
        };
        let baseline = band(&still[0]);
        let place = |app: &mut App, offset: f32, z: f32| {
            for (entity, x) in interactors.into_iter().zip([-1.6, 1.6]) {
                app.world_mut()
                    .unwrap()
                    .get_mut::<Transform>(entity)
                    .unwrap()
                    .translation = Vec3::new(x + offset, 1.38, z);
            }
        };
        place(&mut app, -0.40, -0.17);
        step(&mut app, 1);
        let (enter, report) = capture.draw(app.world(), &[image], &[camera_view]);
        assert_no_gpu_allocations(&report);
        place(&mut app, 0.0, 0.0);
        step(&mut app, 1);
        let rows = app.world().resource::<WorldInteractorState3d>().rows();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.velocity_strength[0] > 7.0));
        let (contact, report) = capture.draw(app.world(), &[image], &[camera_view]);
        assert_no_gpu_allocations(&report);
        let pressed = band(&contact[0]);
        assert_ne!(band(&enter[0]), pressed);
        for i in 0..2 {
            assert!(
                baseline[i] > 600 && pressed[i] < baseline[i] / 2,
                "{i}: baseline {baseline:?} -> pressed {pressed:?}"
            );
        }
        save_capture("grass-trampled", capture.extent, &contact[0]);

        place(&mut app, 9.0, 0.0);
        let mut recovery = Vec::new();
        for steps in [1, 7, 14, 24] {
            step(&mut app, steps);
            let (frames, report) = capture.draw(app.world(), &[image], &[camera_view]);
            assert_no_gpu_allocations(&report);
            recovery.push(band(&frames[0]));
            if steps == 7 {
                save_capture("grass-rebound", capture.extent, &frames[0]);
            }
            if steps == 24 {
                assert_eq!(frames[0], still[0]);
            }
        }
        for i in 0..2 {
            assert!(
                recovery[0][i] < recovery[1][i]
                    && recovery[1][i] < recovery[2][i]
                    && recovery[2][i] <= recovery[3][i],
                "recovery {recovery:?}"
            );
        }
    }

    struct TestCloudShadow;

    use nara_world_3d::CLOUD_LIGHT_MASK;

    impl RenderFeature3d for TestCloudShadow {
        fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
            nara_render_3d::FeatureDescriptor {
                shared_writes: &[nara_render_3d::FeatureTextureWrite {
                    key: CLOUD_LIGHT_MASK,
                    hook: nara_render_3d::FeatureHook::Compute,
                }],
                ..nara_render_3d::FeatureDescriptor::new(
                    nara_render_3d::RenderFeature3dStage::AfterOpaque,
                )
            }
        }

        fn texture_descriptor(
            &self,
            _: &ExtractedView,
            _: nara_render_core::gpu::GraphResourceKey,
        ) -> Option<PooledTextureDescriptor> {
            Some(PooledTextureDescriptor::target(
                Extent2d::new(4, 4).unwrap(),
                wgpu::TextureFormat::Rgba8Unorm,
            ))
        }

        fn publish_view_metadata(
            &self,
            _: &ExtractedView,
            metadata: &mut nara_render_3d::ViewMetadata,
        ) {
            metadata.insert(ProjectedLightMask {
                texture: CLOUD_LIGHT_MASK,
                origin_xz: Vec2::new(-5.0, -2.5),
                inv_extent: 0.2,
                strength: 1.0,
                light_direction: -SUN_POSITION.normalize(),
            });
        }

        fn compute(
            &mut self,
            gpu: &mut RenderFeature3dPrepare<'_, '_>,
            board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            let (map, _) = board.write(CLOUD_LIGHT_MASK)?;
            gpu.encoder()
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("test_grass_cloud_shadow"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: map,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
            Ok(())
        }

        fn draw(
            &mut self,
            _: &mut wgpu::RenderPass<'_>,
            _board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn grass_receives_cloud_transmittance_with_and_without_cascades() {
        let mut clear = Capture::new(384, 256);
        let mut shaded = Capture::with_features(384, 256, |pass| {
            pass.register_feature(TestCloudShadow);
        });
        let mut world = scene();
        world.insert_resource(ShadowConfig3d {
            cascade_resolution: 512,
            shadow_distance: 35.0,
            ..Default::default()
        });
        let field = Arc::new(Heightfield3dAsset::flat(2, 2, Vec2::splat(9.0), 1.0).unwrap());
        let mut grass = FoliageField3d::new(field);
        grass.settings.wind_strength = 0.0;
        world.spawn(grass);
        let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
        let image = clear.image();
        let view = view(
            image,
            camera,
            ViewportRect::from_extent(clear.extent).unwrap(),
            Vec3::new(0.0, 7.0, 7.0),
            Vec3::Y,
            orthographic(8.2),
        );
        for cascades in [false, true] {
            let mut lights = world.query::<&mut DirectionalLight>();
            lights.single_mut(&mut world).unwrap().shadows_enabled = cascades;
            let (clear_pixels, _) = clear.draw(&world, &[image], &[view]);
            let (shaded_pixels, _) = shaded.draw(&world, &[image], &[view]);
            let strip = |pixels, left, right| {
                rectangle(
                    &view,
                    pixels,
                    384,
                    Vec3::new(left, 1.45, -1.5),
                    Vec3::new(right, 1.45, 1.5),
                )
            };
            let unshadowed = &clear_pixels[0];
            let shadowed = &shaded_pixels[0];
            let shaded_grass = strip(unshadowed, -3.7, -0.6)
                .into_iter()
                .zip(strip(shadowed, -3.7, -0.6))
                .filter(|(a, b)| green(*a) && a[1] > b[1].saturating_add(12))
                .count();
            assert!(
                shaded_grass > 800,
                "{shaded_grass} darkened blade pixels with CSM={cascades}"
            );
            assert_eq!(strip(unshadowed, 0.6, 3.7), strip(shadowed, 0.6, 3.7));
            if cascades {
                save_capture("grass-cloud-shadow", shaded.extent, shadowed);
            }
        }
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn procedural_tree_instances_sway_with_matching_cascade_shadows() {
        let mut capture = Capture::new(640, 400);
        let mut world = World::new();
        world.insert_resource(VirtualTime::default());
        world.spawn(AmbientLight {
            color: Color::WHITE,
            intensity: 0.46,
        });
        world.spawn((
            DirectionalLight {
                color: Color::WHITE,
                intensity: 2.5,
                shadows_enabled: true,
            },
            GlobalTransform::from_transform(
                Transform::from_translation(Vec3::new(-2.1, 9.0, -8.0))
                    .try_looking_at(Vec3::ZERO, Vec3::Y)
                    .unwrap(),
            ),
        ));
        world.insert_resource(ShadowConfig3d {
            shadow_distance: 48.0,
            cascade_resolution: 1024,
            normal_bias: 0.0,
            ..Default::default()
        });
        let wind = WorldWind3d {
            direction: Vec2::X,
            speed: 4.0,
            gust_frequency: 0.5,
            gust_strength: 0.8,
            turbulence: 0.45,
            ..Default::default()
        };
        world.spawn(wind);
        let tree = ProceduralTree3d::generate(&TreeParams {
            height: 6.4,
            branch_levels: 2,
            branch_count: 10,
            ..TreeParams::from_species(TreeSpecies3d::Oak, 42)
        })
        .unwrap();
        register_tree_assets(&mut world, &tree);
        let wind_hook = tree.wind_sway_material().unwrap();
        let data =
            [0.0, std::f32::consts::PI].map(|phase| tree.wind_sway_instance(phase, 1.4, 0.20));
        let trees = std::array::from_fn::<_, 2, _>(|i| {
            let x = [-4.2, 4.2][i];
            let pose = GlobalTransform::from_transform(Transform::from_xyz(x, 0.0, -2.0));
            [
                world
                    .spawn((
                        Mesh3d::from_mesh(Arc::clone(&tree.bark()[0])),
                        tree.bark_material(),
                        wind_hook.clone(),
                        data[i],
                        pose,
                    ))
                    .id(),
                world
                    .spawn((
                        Mesh3d::from_mesh(Arc::clone(&tree.canopy()[0])),
                        tree.canopy_material(),
                        wind_hook.clone(),
                        data[i],
                        pose,
                    ))
                    .id(),
            ]
        });
        let ground = MeshAsset::new(
            vec![
                Vec3::new(-20.0, 0.0, -16.0),
                Vec3::new(-20.0, 0.0, 21.0),
                Vec3::new(20.0, 0.0, 21.0),
                Vec3::new(20.0, 0.0, -16.0),
            ],
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes {
                normals: Some(vec![Vec3::Y; 4]),
                ..Default::default()
            },
        )
        .unwrap();
        world.spawn((
            Mesh3d::from_mesh(Arc::new(ground)),
            StandardMaterial::from_asset(Arc::new(
                Material3dAsset::new(Material3dDescriptor {
                    base_color: Color::rgb(0.27, 0.27, 0.27),
                    ..Default::default()
                })
                .unwrap(),
            )),
            NotShadowCaster,
        ));
        let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
        let image = capture.image();
        let view = view(
            image,
            camera,
            ViewportRect::from_extent(capture.extent).unwrap(),
            Vec3::new(0.0, 8.0, 16.0),
            Vec3::new(0.0, 2.8, 0.0),
            orthographic(11.5),
        );
        let (still, _) = capture.draw(&world, &[image], &[view]);
        let time = 0.5;
        world.resource_mut::<VirtualTime>().elapsed = Duration::from_secs_f32(time);
        let (moved, phased_report) = capture.draw(&world, &[image], &[view]);
        for entity in trees[1] {
            world.entity_mut(entity).insert(data[0]);
        }
        let (_, uniform_report) = capture.draw(&world, &[image], &[view]);
        let target = RenderFrameTarget::Image(image);
        assert_eq!(
            phased_report.draw_calls(target),
            uniform_report.draw_calls(target)
        );
        assert_eq!(
            phased_report.world_instances(target),
            uniform_report.world_instances(target)
        );
        let canopy_x = |pixels: &[[u8; 4]], start, end| {
            let (sum, count) = pixels
                .iter()
                .enumerate()
                .filter(|(i, pixel)| (start..end).contains(&(i % 640)) && green(**pixel))
                .fold((0, 0), |(sum, count), (i, _)| (sum + i % 640, count + 1));
            assert!(count > 1_400, "only {count} canopy pixels");
            sum as f32 / count as f32
        };
        let delta = [(0, 320), (320, 640)]
            .map(|(start, end)| canopy_x(&moved[0], start, end) - canopy_x(&still[0], start, end));
        assert!(
            delta[0] > 15.0 && delta[1] < -15.0,
            "per-tree screen displacement {delta:?}"
        );
        save_capture("trees-sway-rest", capture.extent, &still[0]);
        save_capture("trees-sway-displaced", capture.extent, &moved[0]);

        let seasonal_source = include_str!("../../src/trees/seasonal.3d.wesl");
        let after_displace = seasonal_source
            .find("fn tree_blend(")
            .expect("seasonal tree shader should define tree_blend after vertex_displace");
        let control_source = format!(
            "fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {{\n\
                return VertexDisplacement(vec3f(0.0), input.world_normal, input.world_tangent);\n\
            }}\n\n{}",
            &seasonal_source[after_displace..]
        );
        let sway_shader = ProceduralTree3d::wind_sway_shader().unwrap();
        let control_compiled = nara_pbr_shader::compile_material_3d(
            &control_source,
            sway_shader.compiled().parameter_layout(),
            sway_shader.compiled().options(),
        )
        .unwrap();
        let control = ShaderMaterial3d::from_cooked_with_values(
            &nara_pbr_shader::Shader3dAsset::from_compiled(control_compiled),
            wind_hook.parameter_values().unwrap().clone(),
        )
        .unwrap();
        for ((pair, custom), x) in trees.into_iter().zip(data).zip([-4.2_f32, 4.2]) {
            let origin_xz = Vec2::new(x, -2.0);
            for (entity, mesh) in pair.into_iter().zip([&tree.bark()[0], &tree.canopy()[0]]) {
                world.entity_mut(entity).insert((
                    baked_sway(mesh, custom, origin_xz, wind, time),
                    control.clone(),
                ));
            }
        }
        let (baked, _) = capture.draw(&world, &[image], &[view]);
        for entity in trees.into_iter().flatten() {
            world.entity_mut(entity).insert(NotShadowCaster);
        }
        let (no_shadow, _) = capture.draw(&world, &[image], &[view]);
        let shadow = |pixel: [u8; 4], clear: [u8; 4]| {
            clear[0].abs_diff(clear[1]) <= 2
                && clear[1].abs_diff(clear[2]) <= 2
                && clear[1] > 100
                && clear[1] > pixel[1].saturating_add(32)
        };
        let (mut shadows, mut shadow_mismatches, mut moved_shadows, mut canopy_mismatches) =
            (0, 0, 0, 0);
        for (((&moved, &baked), &clear), &still) in moved[0]
            .iter()
            .zip(&baked[0])
            .zip(&no_shadow[0])
            .zip(&still[0])
        {
            if green(moved) != green(baked) {
                canopy_mismatches += 1;
            }
            let actual = shadow(moved, clear);
            shadows += usize::from(actual);
            shadow_mismatches += usize::from(actual != shadow(baked, clear));
            if actual && !shadow(still, clear) && !green(still) && !brown(still) {
                moved_shadows += 1;
            }
        }
        assert!(
            shadows > 2_600 && moved_shadows > 250,
            "shadow pixels {shadows}, newly covered {moved_shadows}"
        );
        assert!(
            canopy_mismatches <= 16,
            "swapped {canopy_mismatches} canopy pixels against baked geometry"
        );
        assert!(
            shadow_mismatches <= 16,
            "mismatched {shadow_mismatches} of {shadows} CSM pixels against baked geometry"
        );
    }

    fn sample_wind_field(wind: WorldWind3d, world_xz: Vec2, time: f32) -> [f32; 4] {
        use nara_scene::spatial::wind3d::{SIZE, texel};

        let wind = wind.sanitized();
        let uv = (world_xz.as_dvec2()
            - wind.direction.as_dvec2() * (f64::from(wind.speed) * f64::from(time)))
            / f64::from(wind.noise_scale);
        let wrap = |v: f64| v.rem_euclid(1.0) as f32;
        let position = Vec2::new(wrap(uv.x), wrap(uv.y)) * SIZE as f32 - 0.5;
        let base = position.floor();
        let weight = position - base;
        let corner = |x, y| texel(base.x as i32 + x, base.y as i32 + y);
        let samples = [corner(0, 0), corner(1, 0), corner(0, 1), corner(1, 1)];
        std::array::from_fn(|channel| {
            let [a, b, c, d] = samples.map(|pixel| f32::from(pixel[channel]));
            let top = a + (b - a) * weight.x;
            let bottom = c + (d - c) * weight.x;
            (top + (bottom - top) * weight.y) * (2.0 / 255.0) - 1.0
        })
    }

    fn baked_sway(
        mesh: &MeshAsset,
        instance: MaterialInstanceData3d,
        origin_xz: Vec2,
        wind: WorldWind3d,
        time: f32,
    ) -> Mesh3d {
        let [phase, sway_scale, flutter_scale, height] = instance.0.to_array();
        let height = height.max(0.5);
        let response = (wind.speed * 0.25).min(1.0);
        let base_phase =
            (phase.clamp(-1.0e6, 1.0e6) * 0.159_154_94).rem_euclid(1.0) * std::f32::consts::TAU;
        let cycles = (time * wind.gust_frequency).rem_euclid(1.0);
        let attrs = mesh.attributes();
        let aux_stream = mesh.aux();
        let mut displaced = Vec::new();
        let mut normals = Vec::new();
        let mut tangents = Vec::new();
        for (i, &local) in mesh.positions().iter().enumerate() {
            let aux = aux_stream.map_or_else(Default::default, |slice| slice[i]);
            let bark = (aux.part_flags & 1) != 0;
            let h = (local.y / height).clamp(0.0, 1.0);
            let field = sample_wind_field(wind, origin_xz + Vec2::new(local.x, local.z), time);
            let gust = 0.75 * field[0] + 0.25 * field[1];
            let sway_phase =
                cycles * std::f32::consts::TAU + base_phase + 0.35 * gust * wind.gust_strength;
            let sway = sway_scale.clamp(0.0, 1.5)
                * response
                * (0.25 + (0.5 + 0.25 * wind.gust_strength) * sway_phase.sin());
            let dir = wind.direction + Vec2::new(field[2], field[3]) * (0.35 * wind.turbulence);
            let along = Vec3::new(dir.x, 0.0, dir.y).normalize();
            let lateral = Vec3::new(-along.z * 0.96, 0.28, along.x * 0.96);
            let angle = aux.wind_phase * std::f32::consts::TAU
                + time * (10.0 + 12.0 * wind.turbulence)
                + base_phase * 1.73
                + local.dot(Vec3::new(2.4, 1.6, -1.9))
                + field[1];
            let amplitude = flutter_scale.clamp(0.0, 0.25)
                * response
                * (0.4 + 0.6 * wind.turbulence)
                * aux.wind_tip_weight
                * if bark { 0.0 } else { 1.0 };
            let ripple = amplitude * angle.sin();
            let branch_sway = if bark {
                sway * 0.12
                    * aux.wind_tip_weight
                    * (sway_phase + aux.wind_phase * std::f32::consts::TAU).sin()
            } else {
                0.0
            };
            let position = local
                + along * (sway * aux.wind_bend_weight + branch_sway)
                + lateral * (ripple * h);
            if local.y == 0.0 && aux.wind_bend_weight == 0.0 && branch_sway == 0.0 {
                assert_eq!(position, local);
            }
            displaced.push(position);
            let dh = if local.y > 0.0 && local.y < height {
                height.recip()
            } else {
                0.0
            };
            let slope = along * (2.0 * sway * h * dh)
                + lateral * (ripple * dh + 1.6 * h * amplitude * angle.cos());
            let n = if (aux.part_flags & 6) != 0 {
                Vec3::from_array(aux.geo_normal).normalize()
            } else {
                attrs.normals.as_ref().unwrap()[i]
            };
            let t = attrs.tangents.as_ref().unwrap()[i];
            normals.push((n - Vec3::Y * (slope.dot(n) / (1.0 + slope.y))).normalize());
            tangents.push((t.truncate() + slope * t.y).normalize().extend(t.w));
        }
        Mesh3d::from_mesh(Arc::new(
            MeshAsset::new(
                displaced,
                mesh.indices().iter().collect(),
                MeshAttributes {
                    normals: Some(normals),
                    tangents: Some(tangents),
                    ..attrs.clone()
                },
            )
            .unwrap()
            .with_aux(aux_stream.map(<[_]>::to_vec))
            .unwrap(),
        ))
    }

    fn register_tree_assets(world: &mut World, tree: &GeneratedTreeLods) {
        world.init_resource::<AssetServer>();
        world.init_resource::<nara_asset::AssetStates>();
        world.init_resource::<nara_asset::AssetEvents>();
        tree.register_lod_assets(world).unwrap();
    }

    mod gpu_native {
        use super::*;
        use nara_render_data_3d::{
            MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, OctahedralImpostorBakeConfig,
        };

        use nara_render_3d::geometry;
        use nara_scene::{EnvironmentFrame3d, EnvironmentHistory3d};

        const SIDE: usize = 384;
        enum Model {
            Oak,
            FixedLeafArea,
            Cherry,
            Rigid,
        }

        struct TreeProbe {
            world: World,
            capture: Capture,
            image: RenderImagePacket,
            view: ExtractedView,
            bark: Entity,
            crown: Entity,
            sun: Entity,
        }

        impl TreeProbe {
            fn new(light: Vec3, shadows: bool, model: Model) -> Self {
                let mut world = World::new();
                world.init_resource::<VirtualTime>();
                world.init_resource::<AssetServer>();
                world.insert_resource(ShadowConfig3d::default());
                world.spawn(AmbientLight {
                    color: Color::WHITE,
                    intensity: 0.28,
                });
                let sun = world
                    .spawn((
                        DirectionalLight {
                            color: Color::WHITE,
                            intensity: 3.,
                            shadows_enabled: shadows,
                        },
                        GlobalTransform::from_transform(
                            Transform::from_translation(light)
                                .try_looking_at(Vec3::ZERO, Vec3::Y)
                                .unwrap(),
                        ),
                    ))
                    .id();
                let species = match model {
                    Model::Cherry => TreeSpecies3d::Yamazakura,
                    _ => TreeSpecies3d::Oak,
                };
                let mut params = TreeParams::from_species(species, 42);
                if matches!(model, Model::Cherry) {
                    params.phenology = Some(species.phenology());
                }
                if matches!(model, Model::FixedLeafArea) {
                    let mut curve = TreeSpecies3d::Oak.phenology();
                    // Hold leaf area fixed so each capture isolates tint and accumulation.
                    for key in &mut curve.seasons {
                        key.leaf_density = 1.;
                        key.snow_cap_weight = 0.;
                    }
                    params.phenology = Some(curve);
                    params.leaf_color = Color::rgb(0.55, 0.55, 0.55);
                    params.leaf_tip_color = Color::WHITE;
                }
                let tree = ProceduralTree3d::new(&params).unwrap();
                let config = OctahedralImpostorBakeConfig {
                    grid_size: 5,
                    cell_size: 256,
                    ..Default::default()
                };
                let mut instance = MultiMesh3dInstance::default();
                let atlas = if matches!(model, Model::Rigid) {
                    use nara_render_data_3d::{ImpostorSubMesh, bake_octahedral_impostor};
                    let sphere = geometry::sphere(3., 32, 16).unwrap();
                    let mut source = ImpostorSubMesh::new(&sphere);
                    source.base_color = Vec3::new(0.12, 0.26, 0.04).extend(1.);
                    instance.transform.translation.y = 4.;
                    bake_octahedral_impostor(config, &[source]).unwrap()
                } else {
                    instance.custom = tree.lods().wind_sway_instance(0., 1.4, 0.).0;
                    tree.lods().bake_impostor(config).unwrap()
                };
                let grove = tree
                    .prepare(&mut world)
                    .unwrap()
                    .spawn_grove_with_atlas(
                        &mut world,
                        MultiMesh3dInstances::new(vec![instance]).unwrap(),
                        [2., 4., 6.],
                        &atlas,
                    )
                    .unwrap();
                let capture = Capture::new(SIDE as u32, SIDE as u32);
                let image = capture.image();
                let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
                let focus = Vec3::Y * 4.;
                let view = view(
                    image,
                    camera,
                    ViewportRect::from_extent(capture.extent).unwrap(),
                    focus + Vec3::Z * 20.,
                    focus,
                    orthographic(12.),
                );
                Self {
                    world,
                    capture,
                    image,
                    view,
                    bark: grove.bark,
                    crown: grove.canopy,
                    sun,
                }
            }

            fn lod(&mut self, terminal: bool) {
                let distance = if terminal { 6. } else { 60. };
                self.world.increment_change_tick();
                self.world
                    .get_mut::<MultiMesh3d>(self.bark)
                    .unwrap()
                    .max_distance = Some(distance);
                self.world.get_mut::<MultiMesh3d>(self.crown).unwrap().lods[2].min_distance =
                    distance;
            }

            fn season(&mut self, phase: f32, snow: f32, name: &str) -> Vec<[u8; 4]> {
                let mut frame = EnvironmentFrame3d::from_cyclic_phase(phase);
                frame.wind.speed = 0.;
                frame.surface_targets.snow = snow;
                self.world.insert_resource(EnvironmentHistory3d::new(frame));
                self.render(name)
            }

            fn render(&mut self, name: &str) -> Vec<[u8; 4]> {
                self.world.increment_change_tick();
                for _ in 0..3 {
                    self.capture.draw(&self.world, &[self.image], &[self.view]);
                }
                let pixels = self
                    .capture
                    .draw(&self.world, &[self.image], &[self.view])
                    .0
                    .remove(0);
                save_capture(name, self.capture.extent, &pixels);
                pixels
            }
        }

        #[test]
        #[ignore = "requires a native WGPU adapter"]
        fn impostor_csm_rejects_crossing_plane_but_accepts_external_blocker() {
            let mut probe = TreeProbe::new(Vec3::Z, true, Model::Oak);
            let mut lit = Vec::new();
            // End at 45 degrees for the off-camera blocker below.
            for angle in [0_f32, 85., 89., 91., 180., 45.] {
                let (x, z) = angle.to_radians().sin_cos();
                let pose = Transform::from_xyz(x, 0., z)
                    .try_looking_at(Vec3::ZERO, Vec3::Y)
                    .unwrap();
                probe
                    .world
                    .entity_mut(probe.sun)
                    .insert(GlobalTransform::from_transform(pose));
                lit = probe.render(&format!("csm-impostor-{angle}"));
                probe.world.entity_mut(probe.crown).insert(NotShadowCaster);
                let reference = probe.render(&format!("csm-no-self-{angle}"));
                let mut checked = [0; 2];
                for (i, (a, b)) in lit.iter().zip(&reference).enumerate() {
                    if green(*b) && b[1] > 80 {
                        checked[usize::from(i % SIDE >= SIDE / 2)] += 1;
                        assert!(
                            a[1].abs_diff(b[1]) <= 10,
                            "self-shadow at {angle} degrees, pixel {i}: {a:?} vs {b:?}"
                        );
                    }
                }
                assert!(checked.iter().all(|&n| n > 100), "{angle}: {checked:?}");
                probe
                    .world
                    .entity_mut(probe.crown)
                    .remove::<NotShadowCaster>();
            }
            // The box is outside the viewport, with its shadow edge through the tree centre.
            probe.world.spawn((
                Mesh3d::from_mesh(geometry::cuboid(Vec3::new(8., 18., 0.2)).unwrap()),
                StandardMaterial::from_color(Color::WHITE),
                GlobalTransform::from_transform(Transform::from_xyz(12., 4., 8.)),
            ));
            let blocked = probe.render("csm-external");
            let mut dark = 0;
            let mut penumbra = 0;
            let mut bright = 0;
            for (i, (a, b)) in lit.iter().zip(&blocked).enumerate() {
                if green(*a) && a[1] > 100 {
                    let loss = a[1].saturating_sub(b[1]);
                    let x = i % SIDE;
                    dark += usize::from(x >= SIDE / 2 && loss > 40);
                    bright += usize::from(x < SIDE / 2 && a[1].abs_diff(b[1]) <= 10 && b[1] > 100);
                    penumbra += usize::from((10..=40).contains(&loss));
                }
            }
            assert!(
                dark > 150 && dark > penumbra && bright > 150,
                "dark {dark}, bright {bright}, partial {penumbra}"
            );
        }

        #[test]
        #[ignore = "requires a native WGPU adapter"]
        fn impostor_backlight_matches_lod2_canopy_and_excludes_trunk() {
            let measure = |probe: &mut TreeProbe, terminal: bool, tag: &str| {
                probe.lod(terminal);
                probe
                    .world
                    .get_mut::<DirectionalLight>(probe.sun)
                    .unwrap()
                    .intensity = 0.;
                let ambient = probe.render(&format!("ambient-{tag}-{terminal}"));
                probe
                    .world
                    .get_mut::<DirectionalLight>(probe.sun)
                    .unwrap()
                    .intensity = 3.;
                let backlit = probe.render(&format!("backlit-{tag}-{terminal}"));
                let mut leaf_gain = 0.0_f32;
                let mut leaf_count = 0usize;
                let mut bark_gains = Vec::new();
                let luma = |p: &[u8; 4]| {
                    0.213 * f32::from(p[0]) + 0.715 * f32::from(p[1]) + 0.072 * f32::from(p[2])
                };
                for (i, (a, b)) in ambient.iter().zip(&backlit).enumerate() {
                    if green(*a) {
                        leaf_gain += luma(b) - luma(a);
                        leaf_count += 1;
                    } else if i / SIDE > 260 && brown(*a) {
                        bark_gains.push(luma(b) - luma(a));
                    }
                }
                assert!(
                    leaf_count > 300 && bark_gains.len() > 10,
                    "{tag}/{terminal}: leaves={leaf_count}, bark={}",
                    bark_gains.len()
                );
                bark_gains.sort_by(f32::total_cmp);
                let leaves = leaf_gain / leaf_count as f32;
                let bark_median = bark_gains[bark_gains.len() / 2];
                assert!(
                    leaves > 20. && bark_median < 1.0,
                    "{tag}/{terminal}: leaves={leaves}, bark_median={bark_median}"
                );
                leaves
            };

            // 1. Unshadowed: verify exact LOD2 <-> LOD3 backlit subsurface energy parity.
            let mut unshadowed = TreeProbe::new(-Vec3::Z, false, Model::Oak);
            let unshadowed_means = [false, true].map(|t| measure(&mut unshadowed, t, "noshadow"));
            assert!(
                (0.65..1.55).contains(&(unshadowed_means[1] / unshadowed_means[0])),
                "unshadowed LOD2 vs LOD3 backlit parity: {unshadowed_means:?}"
            );

            // 2. CSM enabled: verify backlit impostor does not self-shadow away its translucency
            // and still excludes the trunk.
            let mut shadowed = TreeProbe::new(-Vec3::Z, true, Model::Oak);
            let _ = measure(&mut shadowed, false, "csm");
            let _ = measure(&mut shadowed, true, "csm");
        }

        #[test]
        #[ignore = "requires a native WGPU adapter"]
        fn impostor_autumn_and_winter_track_lod2_climate() {
            let mut probe = TreeProbe::new(SUN_POSITION, false, Model::FixedLeafArea);
            let fractions = [false, true].map(|terminal| {
                probe.lod(terminal);
                let mut season = |phase: f32, snow: f32| {
                    probe.season(phase, snow, &format!("season-{terminal}-{phase}-{snow}"))
                };
                let summer = season(1., 0.);
                let autumn = season(2., 0.);
                let bare = season(3., 0.);
                let snow = season(3., 1.);
                let mut trunk = 0;
                for i in 290 * SIDE..320 * SIDE {
                    if brown(summer[i]) {
                        trunk += 1;
                        assert_eq!(summer[i], autumn[i], "autumn tinted trunk at {i}");
                    }
                }
                assert!(trunk > 10, "missing trunk at terminal={terminal}");
                let mut foliage = 0;
                let mut amber = 0;
                let mut white = 0;
                for i in 0..SIDE * SIDE * 2 / 3 {
                    if green(summer[i]) {
                        foliage += 1;
                        amber += usize::from(autumn[i][0] > autumn[i][1].saturating_add(12));
                        white += usize::from(snow[i][2] > bare[i][2].saturating_add(45));
                    }
                }
                assert!(
                    foliage > 300 && amber > foliage / 2 && white > foliage / 15,
                    "{foliage} {amber} {white}"
                );
                [amber, white].map(|n| n as f32 / foliage as f32)
            });
            for channel in 0..2 {
                assert!(
                    (fractions[0][channel] - fractions[1][channel]).abs() < 0.3,
                    "{fractions:?}"
                );
            }
            let mut cherry = TreeProbe::new(SUN_POSITION, false, Model::Cherry);
            let blooms = [false, true].map(|terminal| {
                cherry.lod(terminal);
                let pink =
                    |p: &&[u8; 4]| p[0] > p[1].saturating_add(24) && p[2] > p[1].saturating_add(8);
                let spring = cherry.season(0., 0., &format!("cherry-spring-{terminal}"));
                let summer = cherry.season(1., 0., &format!("cherry-summer-{terminal}"));
                let petals = spring.iter().filter(pink).count();
                assert!(petals > 300, "spring petals {petals}");
                assert_eq!(summer.iter().filter(pink).count(), 0);
                assert!(summer.iter().filter(|&&p| green(p)).count() > 300);
                petals as f32
            });
            assert!(
                (0.5..2.).contains(&(blooms[1] / blooms[0])),
                "pink pixels {blooms:?}"
            );

            let mut rigid = TreeProbe::new(SUN_POSITION, false, Model::Rigid);
            let dry = rigid.season(3., 0., "rigid-dry");
            let snowy = rigid.season(3., 1., "rigid-snow");
            assert!(dry.iter().filter(|&&p| green(p)).count() > 1000);
            let changed = dry.iter().zip(&snowy).filter(|(a, b)| a != b).count();
            assert_eq!(changed, 0, "snow changed a rigid impostor");
        }

        #[test]
        #[ignore = "requires a native WGPU adapter"]
        fn impostor_wind_moves_crown_and_csm_in_phase() {
            let mut probe = TreeProbe::new(Vec3::new(0., 1., 1.), true, Model::Oak);
            probe.world.spawn(WorldWind3d {
                direction: Vec2::X,
                speed: 4.,
                gust_frequency: 0.5,
                gust_strength: 0.45,
                turbulence: 0.,
                ..Default::default()
            });
            let wall = probe
                .world
                .spawn((
                    Mesh3d::from_mesh(geometry::cuboid(Vec3::new(20., 20., 0.1)).unwrap()),
                    StandardMaterial::from_color(Color::rgb(0.45, 0.45, 0.45)),
                    NotShadowCaster,
                ))
                .id();
            for elevation in [45_f32, 60.] {
                // Project the same crown strip 7.25 metres (232 pixels) down the wall,
                // cleanly below the trunk base (y = 320) so the trunk does not bias the shadow centroid.
                let slope = elevation.to_radians().tan();
                let light = Transform::from_xyz(0., slope, 1.)
                    .try_looking_at(Vec3::ZERO, Vec3::Y)
                    .unwrap();
                probe
                    .world
                    .entity_mut(probe.sun)
                    .insert(GlobalTransform::from_transform(light));
                probe
                    .world
                    .entity_mut(wall)
                    .insert(GlobalTransform::from_transform(Transform::from_xyz(
                        0.,
                        2.,
                        -7.25 / slope - 0.05,
                    )));
                let positions = [0.5, 1.5, 2.5].map(|time| {
                    probe.world.resource_mut::<VirtualTime>().elapsed =
                        Duration::from_secs_f32(time);
                    let pixels = probe.render(&format!("impostor-wind-{elevation}-{time}"));
                    let mut sums = [0; 3];
                    let mut counts = [0; 3];
                    for (i, p) in pixels.into_iter().enumerate() {
                        let y = i / SIDE;
                        let part = if (96..128).contains(&y) && green(p) {
                            0
                        } else if (328..360).contains(&y)
                            && p[0].abs_diff(p[1]) < 4
                            && p[1].abs_diff(p[2]) < 4
                            && p[1] < 135
                        {
                            1
                        } else if (318..320).contains(&y) && brown(p) {
                            2
                        } else {
                            continue;
                        };
                        sums[part] += i % SIDE;
                        counts[part] += 1;
                    }
                    assert!(
                        counts[0] > 200 && counts[1] > 200 && counts[2] > 4,
                        "{counts:?}"
                    );
                    [0, 1, 2].map(|i| sums[i] as f32 / counts[i] as f32)
                });
                let delta = [0, 1, 2].map(|i| positions[0][i] - positions[1][i]);
                assert!(
                    delta[0] > 8. && delta[1] > 8. && (delta[0] - delta[1]).abs() < 5.,
                    "{elevation} degrees: {positions:?}"
                );
                // At the root, opposite phases must agree to within one raster pixel.
                assert!(delta[2].abs() < 1., "root slide: {positions:?}");
                for i in 0..3 {
                    assert!(
                        (positions[0][i] - positions[2][i]).abs() < 2.,
                        "{positions:?}"
                    );
                }
            }
        }

        #[test]
        #[ignore = "requires a native WGPU adapter"]
        fn octahedral_grove_restores_both_meshes_on_atlas_eviction() {
            let tree =
                ProceduralTree3d::new(&TreeParams::from_species(TreeSpecies3d::Oak, 42)).unwrap();
            let atlas = tree
                .lods()
                .bake_impostor(OctahedralImpostorBakeConfig {
                    grid_size: 5,
                    cell_size: 128,
                    gutter_px: 3,
                    ..Default::default()
                })
                .unwrap();
            let mut capture = Capture::new(384, 256);
            let mut world = scene();
            world.init_resource::<AssetServer>();
            let prepared = tree.prepare(&mut world).unwrap();
            let grove = prepared
                .spawn_grove_with_atlas(
                    &mut world,
                    MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default()]).unwrap(),
                    [2., 4., 6.],
                    &atlas,
                )
                .unwrap();
            let terminal = world.get::<MultiMesh3d>(grove.canopy).unwrap().lods[2].clone();
            let material = nara_asset::AssetResolver::resolve(&world, terminal.material.as_ref())
                .handle
                .unwrap();
            let mat = world
                .resource::<Assets<Material3dAsset>>()
                .get(material)
                .unwrap();
            let handles: Vec<_> = mat
                .textures()
                .map(|t| {
                    let nara_asset::TextureRef::Image(slot) = t else {
                        panic!("atlas texture")
                    };
                    nara_asset::AssetResolver::resolve(&world, Some(slot))
                        .handle
                        .unwrap()
                })
                .collect();
            assert_eq!(handles.len(), 2);
            let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
            let image = capture.image();
            let view = view(
                image,
                camera,
                ViewportRect::from_extent(capture.extent).unwrap(),
                Vec3::new(10., 6.5, 13.),
                Vec3::new(0., 4.7, 0.),
                CameraProjection::Perspective {
                    fov_y: FRAC_PI_4,
                    near: 0.1,
                    far: Some(100.),
                },
            );
            let mut render = |world: &World| {
                for _ in 0..3 {
                    capture.draw(world, &[image], &[view]);
                }
                capture.draw(world, &[image], &[view]).0.remove(0)
            };
            let billboard = render(&world);
            save_capture("oak-impostor", image.extent(), &billboard);
            assert!(billboard.iter().filter(|&&p| green(p)).count() > 300);
            assert!(billboard.iter().filter(|&&p| brown(p)).count() > 30);
            let mut fallback = None;
            for handle in handles {
                world.increment_change_tick();
                let removed = world
                    .resource_mut::<Assets<ImageAsset>>()
                    .remove(handle)
                    .unwrap();
                let meshes = render(&world);
                save_capture("oak-fallback", image.extent(), &meshes);
                assert!(meshes.iter().filter(|&&p| green(p)).count() > 300);
                assert!(meshes.iter().filter(|&&p| brown(p)).count() > 30);
                assert!(meshes != billboard);
                assert!(fallback.as_ref().is_none_or(|expected| *expected == meshes));
                fallback = Some(meshes);
                world.increment_change_tick();
                world
                    .resource_mut::<Assets<ImageAsset>>()
                    .insert(handle, removed);
                assert!(render(&world) == billboard);
            }
            let fallback = fallback.unwrap();
            let mesh = nara_asset::AssetResolver::resolve(&world, Some(&terminal.mesh))
                .handle
                .unwrap();
            world.increment_change_tick();
            let removed = world
                .resource_mut::<Assets<MeshAsset>>()
                .remove(mesh)
                .unwrap();
            assert!(render(&world) == fallback);
            world.increment_change_tick();
            world
                .resource_mut::<Assets<MeshAsset>>()
                .insert(mesh, removed);
            assert!(render(&world) == billboard);
            world.increment_change_tick();
            let removed = world
                .resource_mut::<Assets<Material3dAsset>>()
                .remove(material)
                .unwrap();
            assert!(render(&world) == fallback);
            world.increment_change_tick();
            world
                .resource_mut::<Assets<Material3dAsset>>()
                .insert(material, Material3dAsset::default());
            assert!(render(&world) == fallback);
            world.increment_change_tick();
            world
                .resource_mut::<Assets<Material3dAsset>>()
                .insert(material, removed);
            assert!(render(&world) == billboard);
        }
    }

    fn save_capture(name: &str, extent: Extent2d, pixels: &[[u8; 4]]) {
        if let Some(dir) = std::env::var_os("NARA_10C3_CAPTURE") {
            let path = std::path::PathBuf::from(dir).join(format!("{name}.png"));
            write_rgba8_png(
                path,
                extent.width,
                extent.height,
                bytemuck::cast_slice(pixels),
            )
            .unwrap();
        }
    }
}

#[cfg(feature = "render")]
#[test]
fn impostor_grove_uses_shared_bounds_and_a_resolvable_masked_descriptor() {
    use nara_ecs::World;
    use nara_render_3d::{MultiMeshDistanceLink, MultiMeshLodBounds, ShaderMaterial3d};
    use nara_render_data_3d::{
        MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, OctahedralImpostorBakeConfig,
    };
    let tree = ProceduralTree3d::new(&TreeParams::from_species(TreeSpecies3d::Pine, 6)).unwrap();
    let atlas = tree
        .lods()
        .bake_impostor(OctahedralImpostorBakeConfig {
            grid_size: 3,
            cell_size: 32,
            gutter_px: 1,
            ..Default::default()
        })
        .unwrap();
    let mut world = World::new();
    world.init_resource::<AssetServer>();
    let prepared = tree.prepare(&mut world).unwrap();
    let records = MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default()]).unwrap();
    let grove = prepared
        .spawn_grove_with_atlas(&mut world, records, [10., 20., 21.], &atlas)
        .unwrap();
    assert_eq!(
        world.get::<MultiMeshDistanceLink>(grove.bark).unwrap().0,
        grove.canopy
    );
    let bounds = |e| world.get::<MultiMeshLodBounds>(e).unwrap().0;
    assert_eq!(bounds(grove.bark), bounds(grove.canopy));
    let bark = world.get::<MultiMesh3d>(grove.bark).unwrap();
    let crown = world.get::<MultiMesh3d>(grove.canopy).unwrap();
    bark.validate().unwrap();
    crown.validate().unwrap();
    assert_eq!(bark.max_distance, Some(crown.lods[2].min_distance));
    assert_eq!(bark.lod_transition_width, crown.lod_transition_width);
    let material_slot = crown.lods[2].material.as_ref().unwrap();
    let handle = nara_asset::AssetResolver::resolve(&world, Some(material_slot))
        .handle
        .unwrap();
    let mat = world
        .resource::<Assets<nara_asset::model::Material3dAsset>>()
        .get(handle)
        .unwrap();
    let shader = ShaderMaterial3d::descriptor_candidate(
        &world,
        mat.descriptor().custom_shader.as_ref().unwrap(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(shader.shared_shader().previous_parameters_binding(), None);
    assert_eq!(shader.textures().count(), 2);
    assert!(shader.textures().all(|t| t.resolve(&world).is_some()));

    let original = material_slot.product_ref().unwrap();
    let mut curve = *tree.lods().phenology();
    curve.seasons[0].blossom_density = 0.88;
    curve.seasons[0].blossom_tint = nara_core::Vec3::new(0.9, 0.2, 0.4);
    ProceduralTree3d::set_phenology(grove, &mut world, curve).unwrap();
    let key = |world: &World| {
        world.get::<MultiMesh3d>(grove.canopy).unwrap().lods[2]
            .material
            .as_ref()
            .unwrap()
            .product_ref()
            .unwrap()
    };
    let changed = key(&world);
    assert_ne!(changed, original);
    let revision = world
        .get::<nara_render_3d::MultiMeshImpostorRevision>(grove.canopy)
        .unwrap();
    let handle = world
        .resource::<AssetServer>()
        .get_product_handle::<nara_asset::model::Material3dAsset>(changed)
        .unwrap();
    let stored = world
        .resource::<Assets<nara_asset::model::Material3dAsset>>()
        .get(handle)
        .unwrap();
    assert_eq!(stored, revision.material.as_ref());
    let binding = stored.descriptor().custom_shader.as_ref().unwrap();
    assert_eq!(
        binding.parameters["blossom_spring"],
        nara_asset::model::CustomShaderParamValue3d::Vec4([0.9, 0.2, 0.4, 0.88])
    );
    curve.seasons[1].blossom_density = -0.;
    ProceduralTree3d::set_phenology(grove, &mut world, curve).unwrap();
    assert_eq!(key(&world), changed);
    ProceduralTree3d::set_phenology(grove, &mut world, *tree.lods().phenology()).unwrap();
    assert_eq!(key(&world), original);
}
