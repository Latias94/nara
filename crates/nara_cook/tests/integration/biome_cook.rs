use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetProductRef, Assets, Heightfield3dAsset, ImportedBundle,
    ImportedProduct, ImporterRegistry, NpakEntryKind, RuntimeAssetSource, TextureRef,
    cooked::NpakArchive,
    image::{ImageAsset, ImageAssetLoader, ImageColorSpace, ImageExtent, ImageFormat},
    load_asset_product_sync,
    model::{
        Material3dAsset, Material3dAssetLoader, Material3dDescriptor, MeshAsset, MeshAssetLoader,
        MeshAttributes,
    },
};
use nara_cook::{
    delivery::{
        DeliveryReport, ExportOptions, cook_project_with_importers, default_importers,
        export_project_for_target_with_importers,
        impostor::{ImpostorProducts, cook_impostor},
    },
    process::ProjectTrust,
    schema::builtin_subsystem_schemas,
};
use nara_core::{AssetId, Vec2, Vec3};
use nara_render_data_3d::{
    BiomeScatter3d, BiomeSpeciesRule3d, HydrologyField3d, LodGroup3d, MultiMesh3d,
    OctahedralImpostorBakeConfig, River3d, ScalarRange3d, SpeciesWind3d, Terrain3dSource,
    WorldRectXz3d,
};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity},
    cooked::{CookedRegistry, CookedScene},
    spatial::Transform,
};
use std::{collections::BTreeMap, fs, path::Path};

fn id(index: u8) -> AssetId {
    format!("0193a100-1111-7000-8000-0000000007{index:02x}")
        .parse()
        .unwrap()
}
fn primary(index: u8) -> AssetProductRef {
    AssetProductRef::primary(id(index))
}
fn write(root: &Path, index: u8, name: &str, importer: &str, source: &str) {
    let path = root.join("assets");
    fs::write(path.join(name), source).unwrap();
    fs::write(
        path.join(format!("{name}.meta")),
        format!(
            r#"AssetMeta(id: "{}", importer: "{importer}", settings: ())"#,
            id(index)
        ),
    )
    .unwrap();
}
fn field(root: &Path, height: f32) {
    write(
        root,
        2,
        "ground.heightfield.ron",
        "nara.heightfield",
        &format!(
            "(version:1,size:(16.0,16.0),height_scale:1.0,data:Grid(rows:2,columns:2,heights:[{height:.1},{height:.1},{height:.1},{height:.1}]))"
        ),
    );
}
fn scene(root: &Path, scatter: &BiomeScatter3d, river: &River3d) {
    let mut doc = SceneDocument::new(id(1).to_string().parse().unwrap());
    let mut row = SceneEntity::new(id(10).to_string().parse().unwrap(), "Grove");
    row.set(&Terrain3dSource {
        heightfield: Some(primary(2)),
        ..Default::default()
    })
    .unwrap();
    row.set(scatter).unwrap();
    row.set(river).unwrap();
    doc.entities.push(row);
    let text = doc
        .to_ron_with(&builtin_subsystem_schemas().unwrap())
        .unwrap();
    write(root, 1, "grove.scene.ron", "nara.scene", &text);
}
fn products() -> (ImportedBundle, ImpostorProducts) {
    let mesh = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes {
            tex_coords_0: Some(vec![Vec2::ZERO, Vec2::X, Vec2::Y]),
            ..Default::default()
        },
    )
    .unwrap();
    let texture = AssetProductRef::named(id(3), "leaves").unwrap();
    let material = Material3dAsset::new(Material3dDescriptor {
        base_color_texture: TextureRef::product(texture).into(),
        ..Default::default()
    })
    .unwrap();
    let image = ImageAsset::new(
        ImageExtent::new(4, 4),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        [41, 167, 36, 255].repeat(16),
    )
    .unwrap();
    let images = BTreeMap::from([(texture, image.clone())]);
    let config = OctahedralImpostorBakeConfig {
        grid_size: 3,
        cell_size: 8,
        gutter_px: 1,
        ..Default::default()
    };
    let baked = cook_impostor(id(4), &mesh, &material, &images, config).unwrap();
    let mesh_product = |key| {
        ImportedProduct::new(
            key,
            NpakEntryKind::Mesh,
            mesh.encode_cooked().unwrap(),
            vec![],
        )
    };
    let bundle = ImportedBundle::new(
        mesh_product(primary(3)),
        vec![
            mesh_product(AssetProductRef::named(id(3), "lod1").unwrap()),
            mesh_product(AssetProductRef::named(id(3), "lod2").unwrap()),
            ImportedProduct::new(
                AssetProductRef::named(id(3), "bark").unwrap(),
                NpakEntryKind::Material3d,
                material.encode_cooked().unwrap(),
                vec![texture],
            ),
            ImportedProduct::new(
                texture,
                NpakEntryKind::Image,
                image.encode_cooked().unwrap(),
                vec![],
            ),
        ],
    )
    .unwrap();
    (bundle, baked)
}
fn register(root: &Path, importers: &mut ImporterRegistry, bundle: ImportedBundle, index: u8) {
    let importer = format!("fixture.biome{index}");
    write(
        root,
        index,
        &format!("tree{index}.fixture"),
        &importer,
        "fixture",
    );
    importers
        .register_path_independent_adapter(importer, "1", move |_, _| Ok(bundle.clone()))
        .unwrap();
}
fn cook(root: &Path, importers: &ImporterRegistry) -> DeliveryReport {
    cook_project_with_importers(
        root,
        ProjectTrust::Untrusted,
        importers.clone(),
        || false,
        |_| {},
    )
    .unwrap()
}

fn verify(
    path: &Path,
    scatter: &BiomeScatter3d,
    river: &River3d,
    baked: &ImpostorProducts,
) -> Vec<[f32; 3]> {
    let archive = NpakArchive::open(path).unwrap();
    let data = archive.read_kind(id(1), NpakEntryKind::Scene).unwrap();
    let scene = CookedScene::parse(&data).unwrap();
    let field = Heightfield3dAsset::from_cooked(
        &archive
            .read_kind(id(2), NpakEntryKind::Heightfield)
            .unwrap(),
    )
    .unwrap();
    let mut water = HydrologyField3d::default();
    water.rebuild([river], [], Default::default());
    let expected = scatter
        .solve(
            WorldRectXz3d {
                min_x: -8.,
                min_z: -8.,
                max_x: 8.,
                max_z: 8.,
            },
            &field,
            &water,
        )
        .unwrap();
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.register_asset_loader(MeshAssetLoader).unwrap();
    app.register_asset_loader(Material3dAssetLoader).unwrap();
    app.register_asset_loader(ImageAssetLoader).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(archive.into()))
        .unwrap();
    let world = app.world_mut().unwrap();
    let mut registry = CookedRegistry::new();
    registry
        .register_builtins()
        .unwrap()
        .register::<BiomeScatter3d>()
        .unwrap()
        .register::<Terrain3dSource>()
        .unwrap()
        .register::<River3d>()
        .unwrap()
        .register::<MultiMesh3d>()
        .unwrap()
        .register::<LodGroup3d>()
        .unwrap();
    let entities = scene.instantiate(world, &registry).unwrap();
    assert_eq!(entities.len(), 5);
    let mut actual = Vec::new();
    let rule = &scatter.species[0];
    for &entity in entities.values() {
        assert!(world.get::<BiomeScatter3d>(entity).is_none());
        let Some(batch) = world.get::<MultiMesh3d>(entity) else {
            assert!(world.get::<Terrain3dSource>(entity).is_some());
            continue;
        };
        let anchor = world.get::<Transform>(entity).unwrap().translation;
        assert_eq!(anchor.x.abs(), 32.);
        assert_eq!(anchor.z.abs(), 32.);
        assert!(world.get::<LodGroup3d>(entity).is_none());
        assert_eq!(
            batch
                .lods
                .iter()
                .map(|l| l.min_distance)
                .collect::<Vec<_>>(),
            rule.lod_distances.unwrap_or([32., 64., 128.])
        );
        assert_eq!(
            batch.lod_transition_width,
            rule.lod_transition_width.unwrap_or(4.)
        );
        let far = &batch.lods[2];
        let meshes = [
            batch.mesh.product_ref(),
            batch.lods[0].mesh.product_ref(),
            batch.lods[1].mesh.product_ref(),
            far.mesh.product_ref(),
        ];
        let materials = [
            batch.material.as_ref().unwrap().product_ref(),
            far.material.as_ref().unwrap().product_ref(),
        ];
        assert_eq!(meshes, [rule.mesh, rule.lod1, rule.lod2, rule.impostor]);
        assert_eq!(materials, [rule.material, rule.impostor_material]);
        for instance in batch.instances.as_slice() {
            assert_eq!(instance.custom.w, rule.wind.unscaled_height);
            assert_eq!(instance.custom.y, rule.wind.sway);
            assert!((instance.transform.matrix3.x_axis.length() - 2.).abs() < 1e-5);
            actual.push((anchor + Vec3::from(instance.transform.translation)).to_array());
        }
        for key in meshes.into_iter().flatten() {
            assert!(scene.asset_dependencies().contains(&key));
            let handle = load_asset_product_sync::<MeshAsset>(world, key).unwrap();
            assert!(world.resource::<Assets<MeshAsset>>().get(handle).is_some());
        }
        for key in materials.into_iter().flatten() {
            assert!(scene.asset_dependencies().contains(&key));
            let handle = load_asset_product_sync::<Material3dAsset>(world, key).unwrap();
            let loaded = world
                .resource::<Assets<Material3dAsset>>()
                .get(handle)
                .unwrap();
            if key == baked.material {
                let binding = loaded.descriptor().custom_shader.as_ref().unwrap();
                assert_eq!(binding.shader, baked.shader);
                assert!(!binding.parameters.contains_key("motion"));
                let params = nara_pbr_shader::OctahedralImpostorParameters::from_binding(binding)
                    .expect("valid octahedral impostor shader binding");
                assert_eq!(params.grid_size, baked.manifest.config.grid_size);
                assert_eq!(params.cell_size, baked.manifest.config.cell_size);
                assert_eq!(params.gutter_px, baked.manifest.config.gutter_px);
            }
        }
    }
    for key in [baked.base_color_alpha, baked.normal_depth_roughness] {
        let handle = load_asset_product_sync::<ImageAsset>(world, key).unwrap();
        let image = world.resource::<Assets<ImageAsset>>().get(handle).unwrap();
        let expected = ImageAsset::from_cooked(&baked.bundle.get(key).unwrap().bytes).unwrap();
        assert_eq!(image.mip_level_count(), baked.manifest.config.mip_count());
        for level in 0..image.mip_level_count() {
            assert_eq!(
                image.decode_mip(level).unwrap(),
                expected.decode_mip(level).unwrap()
            );
        }
    }
    assert_eq!(actual.len(), expected.len());
    for p in expected {
        assert_eq!(
            actual
                .iter()
                .filter(|q| Vec3::from_array(**q)
                    .abs_diff_eq(Vec3::from_array(p.position.map(|v| v as f32)), 0.00001))
                .count(),
            1
        );
    }
    actual
}

#[test]
fn biome_cook_round_trip_is_deterministic_exclusive_and_fresh() {
    let temp = tempfile::tempdir().unwrap();
    let root = &temp.path().join("project");
    fs::create_dir_all(root.join("assets")).unwrap();
    fs::write(
        root.join("nara.toml"),
        format!(
            "[project]\nname='Biome'\nversion='0.1.0'\n[delivery]\nscenes=['{}']\n",
            id(1)
        ),
    )
    .unwrap();
    let (tree, baked) = products();
    assert_eq!(products().1.digest, baked.digest);
    let mut importers = default_importers().unwrap();
    register(root, &mut importers, tree, 3);
    register(root, &mut importers, baked.bundle.clone(), 4);
    let mut scatter = BiomeScatter3d {
        seed: 317,
        species: vec![BiomeSpeciesRule3d {
            mesh: Some(primary(3)),
            material: AssetProductRef::named(id(3), "bark"),
            lod1: AssetProductRef::named(id(3), "lod1"),
            lod2: AssetProductRef::named(id(3), "lod2"),
            impostor: Some(primary(4)),
            impostor_manifest: Some(baked.manifest),
            impostor_material: Some(baked.material),
            inside_water: Some(false),
            scale: ScalarRange3d { min: 2., max: 2. },
            wind: SpeciesWind3d {
                sway: 0.45,
                unscaled_height: 3.5,
                ..Default::default()
            },
            ..Default::default()
        }],
    };
    let mut river = River3d::default();
    river.points[0].position.z = -8.;
    scene(root, &scatter, &river);
    field(root, 1.);
    let first = cook(root, &importers);
    let original = fs::read(&first.archive).unwrap();
    let baseline = verify(&first.archive, &scatter, &river, &baked);
    let repeat = cook(root, &importers);
    assert_eq!(repeat.cache_misses, 0);
    assert_eq!(fs::read(&repeat.archive).unwrap(), original);
    // A minimal locked host package exercises the full release export and its standalone NPAK.
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='biome-probe'\nversion='0.1.0'\nedition='2024'\n[[bin]]\nname='game'\npath='src/main.rs'\n[workspace]\n",
    )
    .unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n[[package]]\nname = \"biome-probe\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    let export = |dir: &str, force| {
        export_project_for_target_with_importers(
            root,
            &temp.path().join(dir),
            ExportOptions {
                force,
                ..Default::default()
            },
            ProjectTrust::Trusted,
            importers.clone(),
            || false,
            |event| eprintln!("{event:?}"),
        )
        .unwrap()
    };
    let a = export("first", true);
    let b = export("second", false);
    assert_eq!(fs::read(a.archive).unwrap(), fs::read(&b.archive).unwrap());
    assert_eq!(baseline, verify(&b.archive, &scatter, &river, &baked));
    scatter.species[0].lod_distances = Some([12., 36., 72.]);
    scatter.species[0].lod_transition_width = Some(0.);
    scene(root, &scatter, &river);
    let hard_cut = cook(root, &importers);
    assert_eq!(
        baseline,
        verify(&hard_cut.archive, &scatter, &river, &baked)
    );
    scatter.species[0].lod_transition_width = Some(2.5);
    scatter.species[0].density = 0.65;
    scene(root, &scatter, &river);
    let changed = cook(root, &importers);
    assert_eq!(changed.cache_misses, 1);
    let sparse = verify(&changed.archive, &scatter, &river, &baked);
    assert_ne!(sparse, baseline);
    field(root, 5.);
    let raised = cook(root, &importers);
    assert!(raised.cache_misses > 0);
    let lifted = verify(&raised.archive, &scatter, &river, &baked);
    assert!(lifted.iter().all(|p| p[1] == 5.));
    assert_ne!(sparse, lifted);
    river.points.iter_mut().for_each(|p| p.half_width = 0.5);
    scene(root, &scatter, &river);
    let narrowed = cook(root, &importers);
    assert_eq!(narrowed.cache_misses, 1);
    assert_ne!(lifted, verify(&narrowed.archive, &scatter, &river, &baked));
    assert_eq!(cook(root, &importers).cache_misses, 0);
}

#[test]
fn neighbour_only_height_and_splat_edits_invalidate_the_owning_cell() {
    use nara_core::IVec3;
    use nara_render_data_3d::{SplatRule3d, TerrainMaterialSplat3d, TerrainSplatTexel3d};
    use nara_scene::{WorldPartitionCellSource, WorldPartitionGridSource};
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(
        root.join("nara.toml"),
        format!(
            "[project]\nname='Partition'\nversion='0.1.0'\n[delivery]\nscenes=['{}']\n",
            id(1)
        ),
    )
    .unwrap();
    let mut importers = default_importers().unwrap();
    register(root, &mut importers, products().0, 3);
    let save = |index, row| {
        let mut doc = SceneDocument::new(id(index).to_string().parse().unwrap());
        doc.entities.push(row);
        let text = doc
            .to_ron_with(&builtin_subsystem_schemas().unwrap())
            .unwrap();
        write(
            root,
            index,
            &format!("{index}.scene.ron"),
            "nara.scene",
            &text,
        );
    };
    let entity = |index| SceneEntity::new(id(index).to_string().parse().unwrap(), "Cell");
    let mut grid = entity(12);
    grid.set(&WorldPartitionGridSource {
        cell_size: 16.,
        cells: (0..2)
            .map(|x| WorldPartitionCellSource {
                coord: IVec3::new(x, 0, 0),
                scene: id(5 + x as u8),
                hlod_scene: None,
                bounds: None,
                priority: 0,
            })
            .collect(),
        ..Default::default()
    })
    .unwrap();
    save(1, grid);
    field(root, 1.);
    let mut left = entity(13);
    left.set(&Transform::from_xyz(8., 0., 8.)).unwrap();
    left.set(&Terrain3dSource {
        heightfield: Some(primary(2)),
        ..Default::default()
    })
    .unwrap();
    let scatter = BiomeScatter3d {
        seed: 17,
        species: vec![BiomeSpeciesRule3d {
            mesh: Some(primary(3)),
            material: AssetProductRef::named(id(3), "bark"),
            min_spacing: 1.5,
            elevation: Some(ScalarRange3d { min: 0., max: 2. }),
            splat: Some(SplatRule3d {
                channel: 0,
                min_weight: 0.5,
            }),
            ..Default::default()
        }],
    };
    left.set(&scatter).unwrap();
    save(5, left);
    let neighbour = |layer| {
        let mut right = entity(14);
        right.set(&Transform::from_xyz(24., 0., 8.)).unwrap();
        let mut source = Terrain3dSource {
            heightfield: Some(primary(7)),
            ..Default::default()
        };
        source.settings.material_splat = Some(
            TerrainMaterialSplat3d::try_new(
                1,
                1,
                [TerrainSplatTexel3d {
                    indices: [layer; 4],
                    weights: [255, 0, 0, 0],
                }],
            )
            .unwrap(),
        );
        right.set(&source).unwrap();
        save(6, right);
    };
    let height = |level: f32| {
        write(
            root,
            7,
            "adjacent.heightfield.ron",
            "nara.heightfield",
            &format!(
                "(version:1,size:(16.0,16.0),data:Grid(rows:2,columns:2,heights:[{level:.1},{level:.1},{level:.1},{level:.1}]))"
            ),
        )
    };
    let count = || {
        let report = cook(root, &importers);
        let archive = NpakArchive::open(&report.archive).unwrap();
        let data = archive.read_kind(id(5), NpakEntryKind::Scene).unwrap();
        let scene = CookedScene::parse(&data).unwrap();
        assert_eq!(scene.entity_count(), 2);
        let mut registry = CookedRegistry::new();
        registry
            .register_builtins()
            .unwrap()
            .register::<Terrain3dSource>()
            .unwrap()
            .register::<MultiMesh3d>()
            .unwrap();
        let prepared = scene.prepare(&registry).unwrap();
        let row = prepared
            .rows()
            .find(|r| r.get::<MultiMesh3d>().is_some())
            .unwrap();
        assert_eq!(
            row.get::<Transform>().unwrap().translation,
            Vec3::new(8., 1., 8.)
        );
        row.get::<MultiMesh3d>().unwrap().instances.as_slice().len()
    };
    neighbour(0);
    height(1.);
    let blocked = count();
    height(3.);
    let free = count();
    assert!(free > blocked);
    height(1.);
    assert_eq!(count(), blocked);
    neighbour(1);
    assert_eq!(count(), free);
}

#[test]
fn compressed_source_bakes_exact_cell_mips_and_hashes_nonvisual_inputs() {
    use nara_cook::delivery::impostor::ImpostorCookError;
    use nara_render_data_3d::{ImpostorSubMesh, bake_octahedral_impostor};
    let (source, expected) = products();
    let config = expected.manifest.config;
    let mesh = MeshAsset::from_cooked(&source.primary().bytes).unwrap();
    let material = Material3dAsset::from_cooked(
        &source
            .get(AssetProductRef::named(id(3), "bark").unwrap())
            .unwrap()
            .bytes,
    )
    .unwrap();
    let texture = material.image_dependencies().next().unwrap();
    let image = ImageAsset::from_cooked(&source.get(texture).unwrap().bytes).unwrap();
    let compressed = image.clone().compress(ImageFormat::Bc7).unwrap();
    let base = compressed.materialize_base_rgba8().unwrap();
    let images = BTreeMap::from([(texture, compressed)]);
    let baked = cook_impostor(id(4), &mesh, &material, &images, config).unwrap();
    assert_ne!(baked.digest, expected.digest);
    let atlas = bake_octahedral_impostor(
        config,
        &[ImpostorSubMesh {
            base_color_map: Some(&base),
            ..ImpostorSubMesh::new(&mesh)
        }],
    )
    .unwrap();
    for (key, reference) in [
        (baked.base_color_alpha, atlas.base_color_alpha),
        (baked.normal_depth_roughness, atlas.normal_depth_roughness),
    ] {
        let image = ImageAsset::from_cooked(&baked.bundle.get(key).unwrap().bytes).unwrap();
        assert_eq!(image.content_hash(), reference.content_hash());
    }
    // Metallic is validated but has no output lane in v1. Its source digest still matters.
    let changed = Material3dAsset::new(Material3dDescriptor {
        metallic: 0.5,
        ..material.descriptor().clone()
    })
    .unwrap();
    let edited = cook_impostor(id(4), &mesh, &changed, &images, config).unwrap();
    assert_ne!(baked.digest, edited.digest);
    assert_eq!(
        baked.bundle.get(baked.base_color_alpha).unwrap().bytes,
        edited.bundle.get(edited.base_color_alpha).unwrap().bytes
    );
    assert!(
        matches!(cook_impostor(id(4),&mesh,&material,&BTreeMap::new(),config),Err(ImpostorCookError::MissingImage(key)) if key==texture)
    );
    // Unrelated extra images in the map must not invalidate the impostor digest.
    let unrelated_key = AssetProductRef::named(id(9), "unrelated").unwrap();
    let mut with_extra = images.clone();
    with_extra.insert(unrelated_key, image.clone());
    let baked_extra = cook_impostor(id(4), &mesh, &material, &with_extra, config).unwrap();
    assert_eq!(baked_extra.digest, baked.digest);

    // BC4 lacks required RGB/green channels and must return UnsupportedFormat.
    let linear = ImageAsset::new(
        image.extent(),
        ImageFormat::Rgba8,
        nara_asset::image::ImageColorSpace::Linear,
        image.pixels().to_vec(),
    )
    .unwrap();
    let bc4 = linear.clone().compress(ImageFormat::Bc4).unwrap();
    let bc4_images = BTreeMap::from([(texture, bc4)]);
    assert!(matches!(
        cook_impostor(id(4), &mesh, &material, &bc4_images, config),
        Err(ImpostorCookError::UnsupportedFormat(ImageFormat::Bc4))
    ));
    // BC5 on a normal slot must reconstruct Z > 0 (never invert normals to -n).
    let tangent_mesh = MeshAsset::new(
        vec![
            Vec3::new(-0.5, -0.5, 0.0),
            Vec3::new(0.5, -0.5, 0.0),
            Vec3::new(0.5, 0.5, 0.0),
            Vec3::new(-0.5, 0.5, 0.0),
        ],
        vec![0, 1, 2, 0, 2, 3],
        nara_asset::model::MeshAttributes {
            normals: Some(vec![Vec3::Z; 4]),
            tangents: Some(vec![nara_core::Vec4::new(1.0, 0.0, 0.0, 1.0); 4]),
            tex_coords_0: Some(vec![
                nara_core::Vec2::new(0.0, 0.0),
                nara_core::Vec2::new(1.0, 0.0),
                nara_core::Vec2::new(1.0, 1.0),
                nara_core::Vec2::new(0.0, 1.0),
            ]),
            ..Default::default()
        },
    )
    .unwrap();
    let bc5_key = AssetProductRef::named(id(9), "normal_bc5").unwrap();
    let flat_normal_rgba = ImageAsset::new(
        image.extent(),
        ImageFormat::Rgba8,
        nara_asset::image::ImageColorSpace::Linear,
        vec![128, 128, 255, 255]
            .into_iter()
            .cycle()
            .take(image.pixels().len())
            .collect(),
    )
    .unwrap();
    let flat_normal_bc5 = flat_normal_rgba.clone().compress(ImageFormat::Bc5).unwrap();
    let mut normal_images_rgba = images.clone();
    normal_images_rgba.insert(bc5_key, flat_normal_rgba);
    let mut normal_images_bc5 = images.clone();
    normal_images_bc5.insert(bc5_key, flat_normal_bc5);
    let with_normal = Material3dAsset::new(Material3dDescriptor {
        normal_texture: nara_asset::TextureRef::product(bc5_key).into(),
        ..material.descriptor().clone()
    })
    .unwrap();
    let baked_rgba = cook_impostor(
        id(4),
        &tangent_mesh,
        &with_normal,
        &normal_images_rgba,
        config,
    )
    .unwrap();
    let baked_bc5 = cook_impostor(
        id(4),
        &tangent_mesh,
        &with_normal,
        &normal_images_bc5,
        config,
    )
    .unwrap();
    assert_eq!(
        baked_bc5
            .bundle
            .get(baked_bc5.normal_depth_roughness)
            .unwrap()
            .bytes,
        baked_rgba
            .bundle
            .get(baked_rgba.normal_depth_roughness)
            .unwrap()
            .bytes
    );
}

#[test]
fn cooked_scatter_respects_cell_bits_and_only_enabled_transition_gaps() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(
        root.join("nara.toml"),
        format!(
            r#"[project]
name='Carved'
version='0.1.0'
[delivery]
scenes=['{}']
"#,
            id(1)
        ),
    )
    .unwrap();
    let mut importers = default_importers().unwrap();
    register(root, &mut importers, products().0, 3);
    // Five columns by two rows of cells. Bit 8 crosses the byte boundary.
    write(
        root,
        2,
        "ground.heightfield.ron",
        "nara.heightfield",
        "(version:1,size:(50.0,20.0),data:Grid(rows:3,columns:6,heights:[1.,1.,1.,1.,1.,1.,1.,1.,1.,1.,1.,1.,1.,1.,1.,1.,1.,1.]))",
    );
    let run = |holes, first: bool, width, expected| {
        let mut terrain = Terrain3dSource {
            heightfield: Some(primary(2)),
            ..Default::default()
        };
        terrain.settings.holes = holes;
        let mut doc = SceneDocument::new(id(1).to_string().parse().unwrap());
        let mut row = SceneEntity::new(id(10).to_string().parse().unwrap(), "Carved");
        row.set(&terrain).unwrap();
        row.set(&Transform::from_xyz(30., 0., 12.)).unwrap();
        row.set(&BiomeScatter3d {
            seed: 7,
            species: vec![BiomeSpeciesRule3d {
                mesh: Some(primary(3)),
                material: AssetProductRef::named(id(3), "bark"),
                lod1: first.then(|| AssetProductRef::named(id(3), "lod1").unwrap()),
                lod2: AssetProductRef::named(id(3), "lod2"),
                lod_distances: Some([10., 12., 13.]),
                lod_transition_width: width,
                ..Default::default()
            }],
        })
        .unwrap();
        doc.entities.push(row);
        write(
            root,
            1,
            "grove.scene.ron",
            "nara.scene",
            &doc.to_ron_with(&builtin_subsystem_schemas().unwrap())
                .unwrap(),
        );
        let report = cook(root, &importers);
        let archive = NpakArchive::open(&report.archive).unwrap();
        let data = archive.read_kind(id(1), NpakEntryKind::Scene).unwrap();
        let scene = CookedScene::parse(&data).unwrap();
        let mut registry = CookedRegistry::new();
        registry
            .register_builtins()
            .unwrap()
            .register::<Terrain3dSource>()
            .unwrap()
            .register::<MultiMesh3d>()
            .unwrap();
        let prepared = scene.prepare(&registry).unwrap();
        let mut occupied = 0u16;
        for row in prepared.rows() {
            let Some(batch) = row.get::<MultiMesh3d>() else {
                continue;
            };
            assert_eq!(batch.lod_transition_width, expected);
            let anchor = row.get::<Transform>().unwrap().translation;
            for instance in batch.instances.as_slice() {
                let p = anchor + Vec3::from(instance.transform.translation);
                let column = ((p.x - 5.) / 10.) as usize;
                let row = ((p.z - 2.) / 10.) as usize;
                occupied |= 1 << (row * 5 + column);
            }
        }
        occupied
    };
    assert_eq!(run(vec![], true, None, 1.), 0x3ff);
    assert_eq!(run(vec![2, 1], true, None, 1.), 0x3ff ^ 0x102);
    assert_eq!(run(vec![2, 1], false, None, 4.), 0x3ff ^ 0x102);
    assert_eq!(run(vec![], true, Some(1.75), 1.75), 0x3ff);
    assert_eq!(run(vec![255, 3], true, None, 1.), 0);
}
