use std::{fs, path::Path};

use nara_asset::{
    AssetProductRef, Heightfield3dAsset, ImportedBundle, ImportedProduct,
    cooked::{NpakArchive, NpakEntryKind},
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
};
use nara_core::{AssetId, Vec2};
use nara_render_data::MultiMesh2d;
use nara_render_data_3d::{Terrain3dSource, TerrainLayer3d};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity, SpriteSource},
    cooked::{CookedPrefab, CookedScene},
};

use super::{
    DeliveryError, DeliveryReport, ENTRY, ProjectTrust, cook_project_with_importers,
    default_importers,
};
use nara_cook::schema::scene_schemas;

const SOURCE: &str = "0193a100-1111-7000-8000-000000000071";
const ENTITY: &str = "0193a100-1111-7000-8000-000000000072";
const HEIGHTFIELD: &str = "heightfield";
const SPRITE_NORMAL: &str = "sprite-normal";
const AUDIO: &str = "audio";
const MULTI_TEXTURE: &str = "multimesh-texture";
const MULTI_NORMAL: &str = "multimesh-normal";
const LAYER_IMAGES: [[&str; 3]; 4] = [
    ["grass-color", "grass-normal", "grass-roughness-ao"],
    ["sand-color", "sand-normal", "sand-roughness-ao"],
    ["stone-color", "stone-normal", "stone-roughness-ao"],
    ["snow-color", "snow-normal", "snow-roughness-ao"],
];

#[test]
fn cook_rejects_heightfield_subproducts_in_every_terrain_texture_slot() {
    let heightfield = subproduct(HEIGHTFIELD);
    let cases = [
        (
            "albedo_texture",
            TerrainLayer3d {
                albedo_texture: Some(heightfield.into()),
                ..Default::default()
            },
        ),
        (
            "normal_texture",
            TerrainLayer3d {
                normal_texture: Some(heightfield.into()),
                ..Default::default()
            },
        ),
        (
            "ao_roughness_height_texture",
            TerrainLayer3d {
                ao_roughness_height_texture: Some(heightfield.into()),
                ..Default::default()
            },
        ),
    ];
    for prefab in [false, true] {
        let project = tempfile::tempdir().unwrap();
        for (field, layer) in &cases {
            for index in 0..4 {
                let mut terrain = Terrain3dSource::default();
                terrain.settings.layers[index] = layer.clone();
                let result = cook_fixture(project.path(), prefab, |entity| {
                    entity.set(&terrain).unwrap()
                });
                assert_heightfield_rejected(
                    result,
                    &format!("prefab={prefab} layers[{index}].{field}"),
                );
            }
        }
    }
}

#[test]
fn cook_rejects_heightfield_subproduct_as_sprite_normal_map() {
    for prefab in [false, true] {
        let project = tempfile::tempdir().unwrap();
        let sprite = SpriteSource {
            normal_map: Some(subproduct(HEIGHTFIELD)),
            ..Default::default()
        };
        let result = cook_fixture(project.path(), prefab, |entity| {
            entity.set(&sprite).unwrap()
        });
        assert_heightfield_rejected(result, &format!("prefab={prefab} SpriteSource.normal_map"));
    }
}

#[test]
fn cook_rejects_audio_subproducts_in_both_multimesh_image_slots() {
    let audio = subproduct(AUDIO);
    for prefab in [false, true] {
        let project = tempfile::tempdir().unwrap();
        for mesh in [
            MultiMesh2d {
                texture: Some(audio.into()),
                normal_map: Some(subproduct(MULTI_NORMAL).into()),
                ..Default::default()
            },
            MultiMesh2d {
                texture: Some(subproduct(MULTI_TEXTURE).into()),
                normal_map: Some(audio.into()),
                ..Default::default()
            },
        ] {
            let error = cook_fixture(project.path(), prefab, |entity| entity.set(&mesh).unwrap())
                .expect_err("a MultiMesh2d image slot refers to Audio");
            assert!(
                matches!(error, DeliveryError::WrongProductKind {
                owner,
                reference,
                expected: NpakEntryKind::Image,
                actual: NpakEntryKind::Audio,
            } if owner == AssetProductRef::primary(ENTRY.parse().unwrap()) && reference == audio),
                "{error}"
            );
        }
    }
}

#[test]
fn cook_packs_exact_terrain_sprite_and_multimesh_image_subproducts() {
    let mut terrain = Terrain3dSource::default();
    for (layer, [color, normal, roughness_ao]) in
        terrain.settings.layers.iter_mut().zip(LAYER_IMAGES)
    {
        layer.albedo_texture = Some(subproduct(color).into());
        layer.normal_texture = Some(subproduct(normal).into());
        layer.ao_roughness_height_texture = Some(subproduct(roughness_ao).into());
    }
    let sprite = SpriteSource {
        normal_map: Some(subproduct(SPRITE_NORMAL)),
        ..Default::default()
    };
    let mesh = MultiMesh2d {
        texture: Some(subproduct(MULTI_TEXTURE).into()),
        normal_map: Some(subproduct(MULTI_NORMAL).into()),
        ..Default::default()
    };
    let mut expected: Vec<_> = LAYER_IMAGES
        .into_iter()
        .flatten()
        .chain([SPRITE_NORMAL, MULTI_TEXTURE, MULTI_NORMAL])
        .map(subproduct)
        .collect();
    expected.sort_unstable();

    let entry: AssetId = ENTRY.parse().unwrap();
    for prefab in [false, true] {
        let project = tempfile::tempdir().unwrap();
        let report = cook_fixture(project.path(), prefab, |entity| {
            entity.set(&terrain).unwrap();
            entity.set(&sprite).unwrap();
            entity.set(&mesh).unwrap();
        })
        .unwrap();
        let archive = NpakArchive::open(&report.archive).unwrap();
        let dependencies = if prefab {
            let bytes = archive.read_kind(entry, NpakEntryKind::Prefab).unwrap();
            CookedPrefab::parse(&bytes)
                .unwrap()
                .asset_dependencies()
                .to_vec()
        } else {
            let bytes = archive.read_kind(entry, NpakEntryKind::Scene).unwrap();
            CookedScene::parse(&bytes)
                .unwrap()
                .asset_dependencies()
                .to_vec()
        };
        assert_eq!(dependencies, expected, "prefab={prefab}");
        for &reference in &expected {
            assert!(
                archive
                    .read_product_kind(reference, NpakEntryKind::Image)
                    .is_ok(),
                "prefab={prefab} image {reference}"
            );
        }
    }
}

fn subproduct(name: &str) -> AssetProductRef {
    AssetProductRef::named(SOURCE.parse().unwrap(), name).unwrap()
}

fn assert_heightfield_rejected(result: Result<DeliveryReport, DeliveryError>, slot: &str) {
    let error = result.expect_err(slot);
    assert!(
        matches!(
            error,
            DeliveryError::WrongProductKind {
                owner,
                reference,
                expected: NpakEntryKind::Image,
                actual: NpakEntryKind::Heightfield,
            } if owner == AssetProductRef::primary(ENTRY.parse().unwrap())
                && reference == subproduct(HEIGHTFIELD)
        ),
        "{slot} returned {error}"
    );
}

fn cook_fixture(
    project: &Path,
    prefab: bool,
    configure: impl FnOnce(&mut SceneEntity),
) -> Result<DeliveryReport, DeliveryError> {
    let (document_kind, roots) = if prefab {
        ("prefab", "assets")
    } else {
        ("scene", "scenes")
    };
    fs::write(project.join("nara.toml"), format!("[project]\nname = 'Image links'\nversion = '0.1.0'\n[delivery]\n{roots} = ['{ENTRY}']\n")).unwrap();
    let assets = project.join("assets");
    fs::create_dir_all(&assets).unwrap();
    let path = assets.join(format!("entry.{document_kind}.ron"));
    fs::write(
        path.with_extension("ron.meta"),
        format!(r#"AssetMeta(id: "{ENTRY}", importer: "nara.{document_kind}", settings: ())"#),
    )
    .unwrap();
    fs::write(assets.join("maps.fixture"), b"maps").unwrap();
    fs::write(
        assets.join("maps.fixture.meta"),
        format!(r#"AssetMeta(id: "{SOURCE}", importer: "fixture.image_bundle", settings: ())"#),
    )
    .unwrap();

    let mut entity = SceneEntity::new(ENTITY.parse().unwrap(), "Surface");
    configure(&mut entity);
    let mut document = SceneDocument::new(ENTRY.parse().unwrap());
    document.entities.push(entity);
    let schemas = scene_schemas(&Default::default()).unwrap();
    document.write_with(path, &schemas).unwrap();

    let mut importers = default_importers().unwrap();
    importers
        .register_path_independent_adapter("fixture.image_bundle", "1", |_, context| {
            let image = |color_space| {
                ImageAsset::new(
                    ImageExtent::new(1, 1),
                    ImageFormat::Rgba8,
                    color_space,
                    vec![128, 128, 255, 255],
                )
                .unwrap()
                .encode_cooked()
                .unwrap()
            };
            let srgb = image(ImageColorSpace::Srgb);
            let linear = image(ImageColorSpace::Linear);
            let heightfield = Heightfield3dAsset::flat(2, 2, Vec2::ONE, 0.0)
                .unwrap()
                .encode_cooked()
                .unwrap();
            let mut products = vec![
                ImportedProduct::new(
                    context.named_subproduct(HEIGHTFIELD)?,
                    NpakEntryKind::Heightfield,
                    heightfield,
                    Vec::new(),
                ),
                ImportedProduct::new(
                    context.named_subproduct(SPRITE_NORMAL)?,
                    NpakEntryKind::Image,
                    linear.clone(),
                    Vec::new(),
                ),
            ];
            let wav = b"RIFF\x26\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\x80\xbb\x00\x00\x00\x77\x01\x00\x02\x00\x10\x00data\x02\x00\x00\x00\x00\x00";
            products.push(ImportedProduct::new(
                context.named_subproduct(AUDIO)?,
                NpakEntryKind::Audio,
                nara_audio::cook_audio(wav).unwrap(),
                Vec::new(),
            ));
            for (name, bytes) in [(MULTI_TEXTURE, &srgb), (MULTI_NORMAL, &linear)] {
                products.push(ImportedProduct::new(
                    context.named_subproduct(name)?,
                    NpakEntryKind::Image,
                    bytes.clone(),
                    Vec::new(),
                ));
            }
            for [color, normal, roughness_ao] in LAYER_IMAGES {
                for (name, bytes) in [(color, &srgb), (normal, &linear), (roughness_ao, &linear)] {
                    products.push(ImportedProduct::new(
                        context.named_subproduct(name)?,
                        NpakEntryKind::Image,
                        bytes.to_vec(),
                        Vec::new(),
                    ));
                }
            }
            // The primary is an Image to expose validation that loses the subproduct key.
            ImportedBundle::new(
                ImportedProduct::new(
                    AssetProductRef::primary(context.source_id()),
                    NpakEntryKind::Image,
                    srgb,
                    Vec::new(),
                ),
                products,
            )
        })
        .unwrap();
    cook_project_with_importers(
        project,
        ProjectTrust::Untrusted,
        importers,
        || false,
        |_| {},
    )
}
