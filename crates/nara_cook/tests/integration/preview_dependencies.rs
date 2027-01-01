use std::{fs, path::Path, time::Duration};

use nara_app::App;

use nara_asset::{
    AssetAppExt, AssetDependencyKind, AssetError, AssetLoadError, AssetPathScope, AssetPlugin,
    AssetProductRef, AssetScanMode, AssetServer, AssetSourcePath, AssetStates, Assets,
    ImportContext, ImportedBundle, ImportedProduct, ImporterRegistry, LoadState, NpakEntryKind,
    PREFAB_IMPORTER, ProjectAssetDatabase, RAW_IMPORTER, RuntimeAssetMode, RuntimeAssetSource,
    SCENE_IMPORTER,
    cook::ImportCache,
    cooked::{AssetBuildManifest, NpakArchive, SegmentId},
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    load_asset_sync,
    model::{MeshAsset, MeshAttributes},
    prepare_asset,
    source::ProjectAssetSource,
    watch::ProjectImportWatchPlugin,
};
use nara_cook::{
    delivery::{DeliveryError, DeliveryReport, cook_project_with_importers, default_importers},
    preview::project_preview_importers,
    process::ProjectTrust,
    schema::builtin_subsystem_schemas,
};
use nara_core::{AssetId, DocumentId, IVec3, Vec3, vfs::DirAssetSource};
use nara_reflect::ComponentSchema;
use nara_render_data::{
    AtmosphereSettings, ColorGradingLut, ColorGradingSettings, GpuParticleEmitter2d, MeshSkin2d,
};
#[cfg(feature = "schema-3d")]
use nara_render_data_3d::{CloudWeatherMap3d, GpuParticleEmitter3d};
use nara_scene::{
    PrefabAssetLoader, SceneAsset, SceneAssetLoader, StreamingVolume3d, WorldPartitionCellSource,
    WorldPartitionGridSource,
    authoring::{PrefabInstance, SceneDocument, SceneEntity},
    cooked::{CookedPrefab, CookedScene},
};

const ENTRY: u8 = 1;
const BRANCH: u8 = 2;
const LEAF: u8 = 3;
const CELL: u8 = 4;
const VOLUME: u8 = 5;
const IMAGES: u8 = 6;
const RAW: u8 = 7;
const IMAGE_BUNDLE_IMPORTER: &str = "fixture.preview-images";

#[test]
fn preview_mix_uses_one_typed_edge_per_clip_on_cold_and_cached_imports() {
    for (modes, kind) in [
        ("Streaming", AssetDependencyKind::Weak),
        ("Resident", AssetDependencyKind::Hard),
        ("Streaming Resident", AssetDependencyKind::Hard),
    ] {
        let project = Project::new();
        project.put(
            "cue.wav",
            LEAF,
            "nara.audio",
            include_bytes!("../fixtures/cue.wav"),
        );
        let stems = modes
            .split_whitespace()
            .enumerate()
            .map(|(i, mode)| format!(r#"(name:"stem{i}",clip:"{}",mode:{mode})"#, asset_id(LEAF)))
            .collect::<Vec<_>>()
            .join(",");
        let weights = modes
            .split_whitespace()
            .enumerate()
            .map(|(i, _)| format!(r#""stem{i}":1.0"#))
            .collect::<Vec<_>>()
            .join(",");
        project.put(
            "mix.audiomix.ron",
            ENTRY,
            nara_asset::AUDIO_MIX_IMPORTER,
            format!(
                r#"(version:1,music:Some((initial_state:"a",stems:[{stems}],
                segments:[(name:"loop",start_frame:0,end_frame:128)],
                states:[(name:"a",segment:"loop",weights:{{{weights}}})])))"#
            ),
        );
        for _ in 0..2 {
            let prepared = prepare_asset(
                &project.preview(),
                asset_id(ENTRY),
                &nara_audio::AudioMixLoader,
            )
            .unwrap();
            assert_eq!(
                prepared.dependency_edges(),
                &[nara_asset::AssetDependencyEdge::new(
                    product(LEAF),
                    Some(NpakEntryKind::Audio),
                    kind
                )]
            );
        }
    }
}

#[test]
fn atmosphere_lut_is_a_hard_image_dependency_on_cold_and_warm_cook() {
    for prefab in [false, true] {
        let project = Project::new();
        project.images();
        let entry = |target| {
            project.entry(
                prefab,
                row_with("Volume", |row| {
                    row.set(&nara_camera_rig::AtmosphereVolume::default())
                        .unwrap();
                    row.set(&AtmosphereSettings {
                        lut: Some(ColorGradingLut::try_from_image(2, target).unwrap()),
                        ..Default::default()
                    })
                    .unwrap();
                }),
            )
        };
        let lut = image_product("particles");
        let kind = entry(lut);
        for _ in 0..2 {
            let archive = NpakArchive::open(&project.cook().unwrap().archive).unwrap();
            let bytes = archive.read_product_kind(product(ENTRY), kind).unwrap();
            assert_eq!(wire_dependencies(kind, &bytes), (vec![lut], vec![]));
        }
        let preview = project
            .preview()
            .backend()
            .read_product(product(ENTRY), Some(kind))
            .unwrap();
        assert!(
            preview
                .dependency_edges
                .iter()
                .any(|edge| edge.target == lut
                    && edge.expected_kind == Some(NpakEntryKind::Image)
                    && edge.kind == AssetDependencyKind::Hard)
        );
        let wrong = image_product("not-an-image");
        entry(wrong);
        assert!(
            matches!(project.cook(),Err(DeliveryError::WrongProductKind {reference,expected:NpakEntryKind::Image,actual:NpakEntryKind::Raw,..}) if reference==wrong)
        );
        let missing = image_product("missing");
        entry(missing);
        assert!(
            matches!(project.cook(),Err(DeliveryError::MissingProduct{reference,..}) if reference==missing)
        );
    }
}

#[test]
fn cook_and_preview_require_secondary_lut_image() {
    let project = Project::new();
    project.images();
    let lut = image_product("particles");
    let kind = project.entry(
        false,
        row_with("Grading", |row| {
            row.set(&ColorGradingSettings {
                secondary_lut: Some(ColorGradingLut::try_from_image(2, lut).unwrap()),
                ..Default::default()
            })
            .unwrap();
        }),
    );
    let archive = NpakArchive::open(&project.cook().unwrap().archive).unwrap();
    let bytes = archive.read_product_kind(product(ENTRY), kind).unwrap();
    assert_eq!(wire_dependencies(kind, &bytes), (vec![lut], Vec::new()));
    let preview = project
        .preview()
        .backend()
        .read_product(product(ENTRY), Some(kind))
        .unwrap();
    assert!(preview.dependency_edges.iter().any(|edge| {
        edge.target == lut
            && edge.expected_kind == Some(NpakEntryKind::Image)
            && edge.kind == AssetDependencyKind::Hard
    }));
}

#[cfg(feature = "schema-3d")]
#[test]
fn cook_and_preview_require_weather_map_and_secondary_lut_images() {
    let project = Project::new();
    project.images();
    let weather = image_product("normal");
    let lut = image_product("particles");
    let kind = project.entry(
        false,
        row_with("Weather and grading", |row| {
            row.set(&CloudWeatherMap3d {
                image: Some(weather.into()),
                ..Default::default()
            })
            .unwrap();
            row.set(&ColorGradingSettings {
                secondary_lut: Some(ColorGradingLut::try_from_image(2, lut).unwrap()),
                ..Default::default()
            })
            .unwrap();
        }),
    );
    let archive = NpakArchive::open(&project.cook().unwrap().archive).unwrap();
    let bytes = archive.read_product_kind(product(ENTRY), kind).unwrap();
    let mut required = vec![weather, lut];
    required.sort_unstable();
    assert_eq!(wire_dependencies(kind, &bytes), (required, Vec::new()));
    let preview = project
        .preview()
        .backend()
        .read_product(product(ENTRY), Some(kind))
        .unwrap();
    for target in [weather, lut] {
        assert!(preview.dependency_edges.iter().any(|edge| {
            edge.target == target
                && edge.expected_kind == Some(NpakEntryKind::Image)
                && edge.kind == AssetDependencyKind::Hard
        }));
    }
}

#[cfg(feature = "schema-3d")]
#[test]
fn cook_and_preview_require_mesh_and_atlas_products_for_3d_particles() {
    let mesh = AssetProductRef::named(asset_id(IMAGES), "particle-mesh").unwrap();
    let atlas = image_product("particles");
    let wrong = image_product("not-an-image");
    for prefab in [false, true] {
        let project = Project::new();
        project.images();
        let entry = |mesh, atlas| {
            project.entry(
                prefab,
                row_with("3D particles", |row| {
                    row.set(&GpuParticleEmitter3d {
                        mesh: Some(mesh),
                        atlas_texture: Some(atlas),
                        ..Default::default()
                    })
                    .unwrap();
                }),
            )
        };
        let kind = entry(mesh, atlas);
        let archive = NpakArchive::open(&project.cook().unwrap().archive).unwrap();
        let bytes = archive.read_product_kind(product(ENTRY), kind).unwrap();
        let mut required = vec![mesh, atlas];
        required.sort_unstable();
        assert_eq!(wire_dependencies(kind, &bytes), (required, Vec::new()));
        let preview = project
            .preview()
            .backend()
            .read_product(product(ENTRY), Some(kind))
            .unwrap();
        for (target, kind) in [(mesh, NpakEntryKind::Mesh), (atlas, NpakEntryKind::Image)] {
            assert!(preview.dependency_edges.iter().any(|edge| {
                edge.target == target
                    && edge.expected_kind == Some(kind)
                    && edge.kind == AssetDependencyKind::Hard
            }));
        }

        for (mesh, atlas, expected) in [
            (wrong, atlas, NpakEntryKind::Mesh),
            (mesh, wrong, NpakEntryKind::Image),
        ] {
            entry(mesh, atlas);
            let error = project.cook().unwrap_err();
            assert!(
                matches!(error, DeliveryError::WrongProductKind {
                owner, reference, expected: kind, actual: NpakEntryKind::Raw,
            } if owner == product(ENTRY) && reference == wrong && kind == expected),
                "{error}"
            );
            let source = project.preview();
            let error = if prefab {
                prepare_asset(&source, asset_id(ENTRY), &PrefabAssetLoader::default()).map(drop)
            } else {
                prepare_asset(&source, asset_id(ENTRY), &SceneAssetLoader::default()).map(drop)
            }
            .unwrap_err();
            assert!(
                matches!(error, AssetLoadError::Request(AssetError::WrongRuntimeProductKind {
                reference, expected: kind, actual: NpakEntryKind::Raw,
            }) if reference == wrong && kind == expected),
                "{error}"
            );
        }
    }
}

#[test]
fn cook_rejects_each_wrong_kind_in_scenes_and_prefabs() {
    let wrong_image = image_product("not-an-image");
    let wrong_scene = asset_id(RAW);
    for prefab in [false, true] {
        let project = Project::new();
        project.images();
        project.chunk("cell.scene.ron", CELL);
        project.put("raw.bin", RAW, RAW_IMPORTER, b"not a scene");
        for (expected, reference, entity) in [
            (
                NpakEntryKind::Image,
                wrong_image,
                row_with("Mesh normal", |entity| set_normal(entity, wrong_image)),
            ),
            (
                NpakEntryKind::Image,
                wrong_image,
                row_with("Particle texture", |entity| {
                    set_texture(entity, wrong_image);
                }),
            ),
            (
                NpakEntryKind::Scene,
                AssetProductRef::primary(wrong_scene),
                row_with("Grid cells", |entity| {
                    set_grid(entity, [asset_id(CELL), wrong_scene]);
                }),
            ),
            (
                NpakEntryKind::Scene,
                AssetProductRef::primary(wrong_scene),
                row_with("Volume scenes", |entity| {
                    set_volume(entity, [asset_id(CELL), wrong_scene]);
                }),
            ),
        ] {
            let name = entity.name.clone();
            project.entry(prefab, entity);
            let error = project.cook().expect_err(&name);
            assert!(
                matches!(
                    error,
                    DeliveryError::WrongProductKind {
                        owner,
                        reference: actual_reference,
                        expected: actual_expected,
                        actual: NpakEntryKind::Raw,
                    } if owner == product(ENTRY)
                        && actual_reference == reference
                        && actual_expected == expected
                ),
                "{name}, prefab={prefab}: {error}"
            );
        }
    }
}

#[test]
fn preview_validates_exact_product_kinds_for_the_four_wave_fields() {
    for prefab in [false, true] {
        let project = Project::new();
        project.images();
        project.put("raw.bin", RAW, RAW_IMPORTER, b"not a scene");
        let wrong_image = image_product("not-an-image");
        let wrong_scene = asset_id(RAW);
        for (expected, reference, row) in [
            (
                NpakEntryKind::Image,
                wrong_image,
                row_with("normal", |row| set_normal(row, wrong_image)),
            ),
            (
                NpakEntryKind::Image,
                wrong_image,
                row_with("texture", |row| set_texture(row, wrong_image)),
            ),
            (
                NpakEntryKind::Scene,
                product(RAW),
                row_with("grid", |row| set_grid(row, [wrong_scene])),
            ),
            (
                NpakEntryKind::Scene,
                product(RAW),
                row_with("volume", |row| set_volume(row, [wrong_scene])),
            ),
        ] {
            project.entry(prefab, row);
            let source = project.preview();
            let error = if prefab {
                prepare_asset(&source, asset_id(ENTRY), &PrefabAssetLoader::default()).map(drop)
            } else {
                prepare_asset(&source, asset_id(ENTRY), &SceneAssetLoader::default()).map(drop)
            }
            .unwrap_err();
            assert!(
                matches!(error, AssetLoadError::Request(AssetError::WrongRuntimeProductKind {
                reference: actual_reference, expected: actual_expected, actual: NpakEntryKind::Raw
            }) if actual_reference == reference && actual_expected == expected),
                "{error}"
            );
        }
    }
}

#[test]
fn preview_checks_deferred_kinds_without_requiring_their_contents() {
    for prefab in [false, true] {
        let project = Project::new();
        project.entry(
            prefab,
            row_with("grid", |row| set_grid(row, [asset_id(CELL)])),
        );
        let prepare = || {
            let source = project.preview();
            if prefab {
                prepare_asset(&source, asset_id(ENTRY), &PrefabAssetLoader::default()).map(drop)
            } else {
                prepare_asset(&source, asset_id(ENTRY), &SceneAssetLoader::default()).map(drop)
            }
        };
        project.put("cell.scene.ron", CELL, SCENE_IMPORTER, b"invalid scene");
        prepare().unwrap();

        project.put(
            "cell.scene.ron",
            CELL,
            nara_asset::IMAGE_IMPORTER,
            b"invalid image",
        );
        let error = prepare().unwrap_err();
        assert!(
            matches!(
                error,
                AssetLoadError::Request(AssetError::WrongRuntimeProductKind {
                    reference, expected: NpakEntryKind::Scene, actual: NpakEntryKind::Image
                }) if reference == product(CELL)
            ),
            "{error}"
        );
    }
}

#[test]
fn preview_repairs_a_failed_scene_when_its_deferred_link_becomes_a_scene() {
    let project = Project::new();
    project.put("cell.scene.ron", CELL, RAW_IMPORTER, b"wrong product kind");
    project.entry(
        false,
        row_with("grid", |row| set_grid(row, [asset_id(CELL)])),
    );
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.set_asset_source(project.preview()).unwrap();
    app.register_asset_loader(SceneAssetLoader::default())
        .unwrap();
    app.add_plugin(ProjectImportWatchPlugin).unwrap();
    assert!(load_asset_sync::<SceneAsset>(app.world_mut().unwrap(), asset_id(ENTRY)).is_err());
    let handle = app
        .world()
        .resource::<AssetServer>()
        .get_product_handle::<SceneAsset>(product(ENTRY))
        .unwrap();
    assert!(matches!(
        app.world()
            .resource::<AssetStates>()
            .state(handle.id())
            .unwrap()
            .load_state(),
        LoadState::Failed { .. }
    ));
    project.chunk("cell.scene.ron", CELL);
    super::update_until(
        &mut app,
        Some(Duration::ZERO),
        Duration::from_secs(5),
        "failed owner was not retried when its target was repaired",
        |app| {
            app.world()
                .resource::<Assets<SceneAsset>>()
                .get(handle)
                .is_some()
        },
    );
    assert_eq!(
        app.world()
            .resource::<AssetStates>()
            .state(handle.id())
            .unwrap()
            .load_state(),
        &LoadState::Loaded
    );
}

#[test]
fn cook_packs_partition_scenes_without_adding_them_to_boot() {
    for prefab in [false, true] {
        let project = Project::new();
        project.images();
        project.chunk("cell.scene.ron", CELL);
        project.chunk("volume.scene.ron", VOLUME);
        let kind = project.entry(prefab, all_links());
        let report = project.cook().unwrap();
        let archive = NpakArchive::open(&report.archive).unwrap();
        let bytes = archive.read_product_kind(product(ENTRY), kind).unwrap();
        let required = required_images();
        let deferred = [product(CELL), product(VOLUME)];
        assert_eq!(
            wire_dependencies(kind, &bytes),
            (required.clone(), deferred.to_vec())
        );
        let manifest =
            AssetBuildManifest::decode(&fs::read(report.segmented.unwrap().manifest).unwrap())
                .unwrap();
        let entry_segment = manifest.index()[&product(ENTRY)].segment;
        assert_eq!(entry_segment == SegmentId::BOOT, !prefab);
        let prefetch = &manifest.descriptor(entry_segment).unwrap().dependencies;
        for reference in required {
            archive
                .read_product_kind(reference, NpakEntryKind::Image)
                .unwrap();
            assert_eq!(manifest.index()[&reference].segment, entry_segment);
        }
        for reference in deferred {
            archive
                .read_product_kind(reference, NpakEntryKind::Scene)
                .unwrap();
            let chunk_segment = manifest.index()[&reference].segment;
            assert_ne!(chunk_segment, entry_segment);
            assert!(!prefetch.contains(&chunk_segment));
        }
    }
}

#[test]
fn preview_keeps_missing_runtime_targets_in_the_right_inventories() {
    for prefab in [false, true] {
        let project = Project::new();
        let kind = project.entry(prefab, all_links());
        let source = project.preview();
        let payload = source
            .backend()
            .read_product(product(ENTRY), Some(kind))
            .unwrap();
        assert_eq!(payload.mode, RuntimeAssetMode::Cooked);
        assert_eq!(payload.dependencies, required_images());
        for reference in required_images() {
            assert!(
                payload
                    .dependency_edges
                    .iter()
                    .any(|edge| edge.target == reference
                        && edge.expected_kind == Some(NpakEntryKind::Image)
                        && edge.kind.is_required())
            );
        }
        for reference in [product(CELL), product(VOLUME)] {
            assert!(
                payload
                    .dependency_edges
                    .iter()
                    .any(|edge| edge.target == reference
                        && edge.expected_kind == Some(NpakEntryKind::Scene)
                        && edge.kind == AssetDependencyKind::Weak)
            );
        }
        assert_eq!(
            wire_dependencies(kind, &payload.bytes),
            (required_images(), vec![product(CELL), product(VOLUME)])
        );
        let error = project.cook().unwrap_err();
        assert!(
            matches!(
                error,
                DeliveryError::MissingProduct { reference, owner: Some(owner), .. }
                    if reference == product(CELL) && owner == product(ENTRY)
            ),
            "{error}"
        );

        let prepare = |source: &RuntimeAssetSource| {
            let id = asset_id(ENTRY);
            if prefab {
                prepare_asset(source, id, &PrefabAssetLoader::default())
                    .map(|asset| asset.dependency_edges().to_vec())
            } else {
                prepare_asset(source, id, &SceneAssetLoader::default())
                    .map(|asset| asset.dependency_edges().to_vec())
            }
        };
        let error = prepare(&source).unwrap_err();
        assert!(
            matches!(error, AssetLoadError::NotFound { reference }
                if required_images().contains(&reference)),
            "{error}"
        );
        project.images();
        let edges = prepare(&project.preview()).unwrap();
        for reference in required_images() {
            assert!(
                edges
                    .iter()
                    .any(|edge| edge.target == reference && edge.kind.is_required())
            );
        }
        for reference in [product(CELL), product(VOLUME)] {
            let linked = edges
                .iter()
                .filter(|edge| edge.target == reference)
                .collect::<Vec<_>>();
            assert!(!linked.is_empty());
            assert!(
                linked
                    .iter()
                    .all(|edge| edge.kind == AssetDependencyKind::Weak)
            );
        }
    }
}

#[test]
fn preview_tracks_nested_prefab_source_reads_separately_from_product_metadata() {
    for prefab in [false, true] {
        let project = Project::new();
        project.images();
        project.chunk("cell.scene.ron", CELL);
        project.chunk("volume.scene.ron", VOLUME);
        project.document("leaf.prefab.ron", LEAF, PREFAB_IMPORTER, all_links());
        project.document("branch.prefab.ron", BRANCH, PREFAB_IMPORTER, mount(LEAF));
        let kind = project.entry(prefab, mount(BRANCH));

        let importers = Project::importers(true);
        let directory = DirAssetSource::new(project.path()).unwrap();
        let assets = AssetSourcePath::new("assets").unwrap();
        let database = ProjectAssetDatabase::scan_with_importers(
            project.path(),
            std::slice::from_ref(&assets),
            AssetScanMode::ReadOnly,
            &importers,
        )
        .unwrap();
        let source = ProjectAssetSource::new(&directory, &database);
        let entry = database.record_for_stable_id(asset_id(ENTRY)).unwrap();
        let context = ImportContext::new(entry.meta().unwrap(), "test")
            .with_project_source(&source, AssetPathScope::under(assets));
        let cache = ImportCache::new(project.path()).unwrap();
        let bytes = fs::read(project.path().join(entry.path().as_str())).unwrap();
        let read = || {
            cache
                .get_or_import_bundle_with_dependencies(&importers, &bytes, &context)
                .unwrap()
        };
        let (cold, inputs, hit) = read();
        assert!(!hit);
        let inputs = inputs.unwrap();
        assert_eq!(
            inputs
                .files()
                .keys()
                .map(AssetSourcePath::as_str)
                .collect::<Vec<_>>(),
            ["assets/branch.prefab.ron", "assets/leaf.prefab.ron"]
        );
        assert!(inputs.files().values().all(|input| input.content.is_some()));
        let (warm, warm_inputs, hit) = read();
        assert!(hit);
        assert_eq!(warm, cold);
        assert_eq!(warm_inputs.as_ref(), Some(&inputs));
        assert_eq!(warm.primary().dependencies, required_images());
        assert_eq!(
            wire_dependencies(kind, &warm.primary().bytes),
            (required_images(), vec![product(CELL), product(VOLUME)])
        );

        let revised = row_with("Revised prefab", |row| {
            set_texture(row, image_product("particles"))
        });
        project.document("leaf.prefab.ron", LEAF, PREFAB_IMPORTER, revised);
        let (updated, _, hit) = read();
        assert!(!hit);
        let updated = updated.primary();
        assert_ne!(updated.bytes, warm.primary().bytes);
        let revised_required = vec![image_product("particles")];
        assert_eq!(updated.dependencies, revised_required);
        assert_eq!(
            wire_dependencies(kind, &updated.bytes),
            (revised_required, Vec::new())
        );
    }
}

struct Project {
    root: tempfile::TempDir,
    schemas: Vec<ComponentSchema>,
}

impl Project {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("assets")).unwrap();
        Self {
            root,
            schemas: builtin_subsystem_schemas().unwrap(),
        }
    }

    fn path(&self) -> &Path {
        self.root.path()
    }

    fn document(&self, name: &str, id: u8, importer: &str, entity: SceneEntity) {
        let mut document =
            SceneDocument::new(DocumentId::try_from_uuid(asset_id(id).as_uuid()).unwrap());
        document.entities.push(entity);
        let text = document
            .to_ron_for_path(Path::new(name), &self.schemas)
            .unwrap();
        self.put(name, id, importer, text);
    }

    fn put(&self, name: &str, id: u8, importer: &str, bytes: impl AsRef<[u8]>) {
        let assets = self.path().join("assets");
        fs::write(assets.join(name), bytes).unwrap();
        let id = asset_id(id);
        fs::write(
            assets.join(format!("{name}.meta")),
            format!(r#"(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    }

    fn entry(&self, prefab: bool, entity: SceneEntity) -> NpakEntryKind {
        let (name, importer, roots, kind) = if prefab {
            (
                "entry.prefab.ron",
                PREFAB_IMPORTER,
                "assets",
                NpakEntryKind::Prefab,
            )
        } else {
            (
                "entry.scene.ron",
                SCENE_IMPORTER,
                "scenes",
                NpakEntryKind::Scene,
            )
        };
        let id = asset_id(ENTRY);
        fs::write(
            self.path().join("nara.toml"),
            format!(
                "[project]\nname='Product links'\nversion='0.1.0'\n[delivery]\n{roots}=['{id}']\n"
            ),
        )
        .unwrap();
        self.document(name, ENTRY, importer, entity);
        kind
    }

    fn chunk(&self, name: &str, id: u8) {
        self.document(name, id, SCENE_IMPORTER, row_with(name, |_| {}));
    }

    fn images(&self) {
        self.put(
            "images.fixture",
            IMAGES,
            IMAGE_BUNDLE_IMPORTER,
            b"image bundle",
        );
    }

    fn cook(&self) -> Result<DeliveryReport, DeliveryError> {
        cook_project_with_importers(
            self.path(),
            ProjectTrust::Untrusted,
            Self::importers(false),
            || false,
            |_| {},
        )
    }

    fn preview(&self) -> RuntimeAssetSource {
        RuntimeAssetSource::from_project_dir_with_importers_and_cache(
            self.path(),
            "assets",
            Self::importers(true),
        )
        .unwrap()
    }

    fn importers(preview: bool) -> ImporterRegistry {
        let mut importers = if preview {
            project_preview_importers(&Default::default()).unwrap()
        } else {
            default_importers().unwrap()
        };
        importers
            .register_path_independent_adapter(IMAGE_BUNDLE_IMPORTER, "1", |bytes, context| {
                let image = ImageAsset::new(
                    ImageExtent::new(1, 1),
                    ImageFormat::Rgba8,
                    ImageColorSpace::Linear,
                    vec![128, 128, 255, 255],
                )
                .unwrap()
                .encode_cooked()
                .unwrap();
                let primary = ImportedProduct::new(
                    AssetProductRef::primary(context.source_id()),
                    NpakEntryKind::Raw,
                    bytes.to_vec(),
                    Vec::new(),
                );
                ImportedBundle::new(
                    primary,
                    vec![
                        ImportedProduct::new(
                            context.named_subproduct("normal")?,
                            NpakEntryKind::Image,
                            image.clone(),
                            Vec::new(),
                        ),
                        ImportedProduct::new(
                            context.named_subproduct("particles")?,
                            NpakEntryKind::Image,
                            image,
                            Vec::new(),
                        ),
                        ImportedProduct::new(
                            context.named_subproduct("not-an-image")?,
                            NpakEntryKind::Raw,
                            bytes.to_vec(),
                            Vec::new(),
                        ),
                        ImportedProduct::new(
                            context.named_subproduct("particle-mesh")?,
                            NpakEntryKind::Mesh,
                            MeshAsset::new(
                                vec![Vec3::ZERO, Vec3::X, Vec3::Y],
                                vec![0, 1, 2],
                                MeshAttributes::default(),
                            )
                            .unwrap()
                            .encode_cooked()
                            .unwrap(),
                            Vec::new(),
                        ),
                    ],
                )
            })
            .unwrap();
        importers
    }
}

fn asset_id(number: u8) -> AssetId {
    format!("0193a100-1111-7000-8000-0000000000{number:02x}")
        .parse()
        .unwrap()
}

fn product(number: u8) -> AssetProductRef {
    AssetProductRef::primary(asset_id(number))
}

fn image_product(name: &str) -> AssetProductRef {
    AssetProductRef::named(asset_id(IMAGES), name).unwrap()
}

fn required_images() -> Vec<AssetProductRef> {
    let mut images = vec![image_product("normal"), image_product("particles")];
    images.sort_unstable();
    images
}

fn row_with(name: &str, configure: impl FnOnce(&mut SceneEntity)) -> SceneEntity {
    let mut row = SceneEntity::new(
        "0193a100-1111-7000-8000-000000000100".parse().unwrap(),
        name,
    );
    configure(&mut row);
    row
}

fn mount(prefab: u8) -> SceneEntity {
    row_with("Mount", |row| {
        row.prefab = Some(PrefabInstance::new(asset_id(prefab)))
    })
}

fn all_links() -> SceneEntity {
    row_with("Links", |row| {
        set_normal(row, image_product("normal"));
        set_texture(row, image_product("particles"));
        set_grid(row, [asset_id(CELL)]);
        set_volume(row, [asset_id(VOLUME)]);
    })
}

fn set_normal(row: &mut SceneEntity, reference: AssetProductRef) {
    row.set(&MeshSkin2d {
        normal_map: Some(reference.into()),
        ..Default::default()
    })
    .unwrap();
}

fn set_texture(row: &mut SceneEntity, reference: AssetProductRef) {
    row.set(&GpuParticleEmitter2d {
        texture: Some(reference.into()),
        ..Default::default()
    })
    .unwrap();
}

fn set_grid(row: &mut SceneEntity, scenes: impl IntoIterator<Item = AssetId>) {
    row.set(&WorldPartitionGridSource {
        cells: (0..)
            .zip(scenes)
            .map(|(x_coord, scene)| WorldPartitionCellSource {
                coord: IVec3::new(x_coord, 0, 0),
                scene,
                hlod_scene: None,
                bounds: None,
                priority: 0,
            })
            .collect(),
        ..Default::default()
    })
    .unwrap();
}

fn set_volume(row: &mut SceneEntity, scenes: impl IntoIterator<Item = AssetId>) {
    row.set(&StreamingVolume3d {
        scenes: scenes.into_iter().collect(),
        ..Default::default()
    })
    .unwrap();
}

fn wire_dependencies(
    kind: NpakEntryKind,
    bytes: &[u8],
) -> (Vec<AssetProductRef>, Vec<AssetProductRef>) {
    if kind == NpakEntryKind::Scene {
        let scene = CookedScene::parse(bytes).unwrap();
        (
            scene.asset_dependencies().to_vec(),
            scene.deferred_asset_dependencies().to_vec(),
        )
    } else {
        let prefab = CookedPrefab::parse(bytes).unwrap();
        (
            prefab.asset_dependencies().to_vec(),
            prefab.deferred_asset_dependencies().to_vec(),
        )
    }
}

#[test]
fn old_camera_receipt_requires_recook_with_identical_inputs() {
    use nara_cook::delivery::verify_bake_archive;
    let project = Project::new();
    project.entry(
        false,
        row_with("Music", |row| {
            row.set(&nara_camera_rig::AtmosphereVolume::default())
                .unwrap()
        }),
    );
    let archive = project.cook().unwrap().archive;
    let verify = || verify_bake_archive(project.path(), &project.path().join("assets"));
    verify().unwrap();
    let receipt = archive.with_file_name("game.npak.receipt.json");
    let text = fs::read_to_string(&receipt).unwrap();
    assert!(text.contains("nara.cook.texture-target.v5"));
    for old in [
        "nara.cook.texture-target.v4",
        "nara.cook.texture-target.v3",
        "nara.cook.mtoon.v2",
        "nara.cook.unified-camera.v1",
        "nara.cook.unified-spatial.v1",
    ] {
        fs::write(&receipt, text.replace("nara.cook.texture-target.v5", old)).unwrap();
        assert!(
            matches!(verify(), Err(DeliveryError::RecookRequired(reason)) if reason.to_string().contains("ABI"))
        );
    }
}

#[test]
fn atmosphere_settings_require_a_volume_on_the_same_entity() {
    for prefab in [false, true] {
        let project = Project::new();
        let row = row_with("Orphan", |row| {
            row.set(&AtmosphereSettings::default()).unwrap()
        });
        let id = row.id;
        project.entry(prefab, row);
        let error = project.cook().unwrap_err().to_string();
        assert!(
            error.contains("entry.")
                && error.contains(&id.to_string())
                && error.contains("AtmosphereVolume"),
            "{error}"
        );
        project.entry(
            prefab,
            row_with("Music", |row| {
                row.set(&nara_camera_rig::AtmosphereVolume::default())
                    .unwrap()
            }),
        );
        project.cook().unwrap();
    }
}
