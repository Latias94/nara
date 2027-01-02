use super::*;

#[test]
fn cook_validates_builtin_render_ui_particle_and_stream_audio_links_for_scenes_and_prefabs() {
    use nara_asset::{
        AssetMeta, ImportContext, ImportedBundle, ImportedProduct,
        model::{
            Material3dAsset, Material3dDescriptor, MeshAsset, ModelAsset, ModelNode, ModelPrimitive,
        },
    };
    use nara_audio::AudioStreamPlayer;
    use nara_core::{Affine3A, DocumentId, EntityUuid, Vec2, Vec3};
    use nara_render_data::{
        LightSurface2d, LocalLightOptics2d, ParticleEmitter2d, ParticleEmitterConfig,
    };
    use nara_render_data_3d::{LodGroup3d, LodLevel3d, WorldUi3d, WorldUiResolution};
    use nara_scene::authoring::{SceneDocument, SceneEntity};
    use nara_scene::cooked::{CookedPrefab, CookedScene};

    const MODEL: &str = "0513a100-1111-7000-8000-000000000040";
    const FRET: &str = "0513a100-1111-7000-8000-000000000041";
    const OGG: &str = "0513a100-1111-7000-8000-000000000042";
    const WAV: &str = "0513a100-1111-7000-8000-000000000043";
    const RUNTIME_PREFAB: &str = "0513a100-1111-7000-8000-000000000044";
    const NODE: &str = "0513a100-1111-7000-8000-000000000045";

    fn minimal_pcm_wav() -> Vec<u8> {
        let pcm: [u8; 4] = [0, 8, 0, 16];
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1_u16.to_le_bytes()); // mono
        wav.extend_from_slice(&48_000_u32.to_le_bytes());
        wav.extend_from_slice(&(48_000_u32 * 2).to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&16_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        wav.extend_from_slice(&pcm);
        wav
    }

    let model_meta = AssetMeta::from_ron(format!(
        r#"AssetMeta(id: "{MODEL}", importer: "fixture.lod_model", settings: ())"#
    ))
    .unwrap();
    let model_ctx = ImportContext::new(&model_meta, "test");
    let mesh_ref = model_ctx.named_subproduct("mesh").unwrap();
    let material3d_ref = model_ctx.named_subproduct("mat").unwrap();
    let png_ref = AssetProductRef::primary(PNG.parse().unwrap());
    let material2d_ref = AssetProductRef::primary(MATERIAL.parse().unwrap());
    let fret_ref = AssetProductRef::primary(FRET.parse().unwrap());
    let ogg_id: AssetId = OGG.parse().unwrap();
    let wav_id: AssetId = WAV.parse().unwrap();
    let png_id: AssetId = PNG.parse().unwrap();
    let entity_id: EntityUuid = NODE.parse().unwrap();

    let build_importers = || {
        let mut importers = default_importers().unwrap();
        importers
            .register_adapter("fixture.lod_model", "1", |_bytes, context| {
                let mesh_ref = context.named_subproduct("mesh")?;
                let mat_ref = context.named_subproduct("mat")?;
                let mesh = MeshAsset::new(
                    vec![Vec3::ZERO, Vec3::X, Vec3::Y],
                    vec![0, 1, 2],
                    Default::default(),
                )
                .unwrap();
                let material = Material3dAsset::new(Material3dDescriptor::default()).unwrap();
                let model = ModelAsset::new(vec![ModelNode {
                    id: "0193a100-1111-7000-8000-000000000081".parse().unwrap(),
                    name: "LodModel".into(),
                    parent: None,
                    local_transform: Affine3A::IDENTITY,
                    primitives: vec![ModelPrimitive {
                        mesh: mesh_ref,
                        material: Some(mat_ref),
                    }],
                    skin: None,
                    morph_weights: None,
                    camera: None,
                    light: None,
                }])
                .unwrap();
                ImportedBundle::new(
                    ImportedProduct::new(
                        AssetProductRef::primary(context.source_id()),
                        NpakEntryKind::Model,
                        model.encode_cooked().unwrap(),
                        vec![mesh_ref, mat_ref],
                    ),
                    vec![
                        ImportedProduct::new(
                            mesh_ref,
                            NpakEntryKind::Mesh,
                            mesh.encode_cooked().unwrap(),
                            Vec::new(),
                        ),
                        ImportedProduct::new(
                            mat_ref,
                            NpakEntryKind::Material3d,
                            material.encode_cooked().unwrap(),
                            Vec::new(),
                        ),
                    ],
                )
                .map_err(nara_asset::ImportError::adapter)
            })
            .unwrap();
        importers
    };

    let valid_lod = LodGroup3d {
        levels: vec![LodLevel3d {
            max_distance: Some(15.0),
            mesh: mesh_ref.into(),
            material: Some(material3d_ref.into()),
        }],
        hysteresis: 0.5,
    };
    let valid_ui = WorldUi3d::from_document(
        fret_ref,
        Vec2::ONE,
        WorldUiResolution {
            width: 128,
            height: 64,
        },
    )
    .with_template("Hud");
    let valid_particles = ParticleEmitter2d::new(ParticleEmitterConfig {
        texture: Some(png_ref),
        ..Default::default()
    })
    .unwrap();
    let valid_stream = AudioStreamPlayer::new(ogg_id);

    let schemas = nara_cook::schema::scene_schemas(&ComponentSchemaCatalog::default()).unwrap();

    for as_prefab in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path();
        fixture(project);
        let root = project.join("assets");
        let put = |name: &str, id: &str, importer: &str, bytes: &[u8]| {
            fs::write(root.join(name), bytes).unwrap();
            fs::write(
                root.join(format!("{name}.meta")),
                format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
            )
            .unwrap();
        };
        put("lod.shape", MODEL, "fixture.lod_model", b"lod");
        put(
            "hud.fret",
            FRET,
            "nara.fret",
            br#"
@fret(1)
export component Hud() {
    frame(key: "panel", w: 8px, h: 8px)
}
"#,
        );
        put(
            "stream.ogg",
            OGG,
            "nara.audio",
            include_bytes!("../../fixtures/long-stream.ogg"),
        );
        put("sfx.wav", WAV, "nara.audio", &minimal_pcm_wav());

        let (owner_id, filename, importer, manifest) = if as_prefab {
            (
                RUNTIME_PREFAB.parse::<AssetId>().unwrap(),
                "bundle.prefab.ron",
                "nara.prefab",
                format!(
                    "[project]\nname = \"Links\"\nversion = \"0.1.0\"\n[delivery]\nscenes = []\nassets = [\"{RUNTIME_PREFAB}\"]\n"
                ),
            )
        } else {
            (
                ENTRY.parse::<AssetId>().unwrap(),
                "entry.scene.ron",
                "nara.scene",
                format!(
                    "[project]\nname = \"Links\"\nversion = \"0.1.0\"\n[delivery]\nscenes = [\"{ENTRY}\"]\n"
                ),
            )
        };
        let owner = AssetProductRef::primary(owner_id);
        fs::write(project.join("nara.toml"), manifest).unwrap();

        let write_doc = |row: SceneEntity| {
            let mut doc =
                SceneDocument::new(DocumentId::try_from_uuid(owner_id.as_uuid()).unwrap());
            doc.entities.push(row);
            let ron = doc.to_ron_with(&schemas).unwrap();
            put(filename, &owner_id.to_string(), importer, ron.as_bytes());
        };
        let cook = || {
            cook_project_with_importers(
                project,
                ProjectTrust::Untrusted,
                build_importers(),
                || false,
                |_| {},
            )
        };

        // Positive case: all four new components cook cleanly and package the deferred Ogg Vorbis.
        let mut row = SceneEntity::new(entity_id, "Valid Builtins");
        row.set(&valid_lod).unwrap();
        row.set(&valid_ui).unwrap();
        row.set(&valid_particles).unwrap();
        row.set(&valid_stream).unwrap();
        write_doc(row);
        let report = cook().unwrap();
        let archive = NpakArchive::from_bytes(fs::read(&report.archive).unwrap()).unwrap();
        assert!(archive.entry(ogg_id).is_some(), "deferred Vorbis packaged");
        let payload = archive
            .read_kind(
                owner_id,
                if as_prefab {
                    NpakEntryKind::Prefab
                } else {
                    NpakEntryKind::Scene
                },
            )
            .unwrap();
        if as_prefab {
            let prefab = CookedPrefab::parse(&payload).unwrap();
            assert!(
                !prefab
                    .asset_dependencies()
                    .contains(&AssetProductRef::primary(ogg_id))
            );
            assert_eq!(
                prefab.deferred_asset_dependencies(),
                &[AssetProductRef::primary(ogg_id)]
            );
        } else {
            let scene = CookedScene::parse(&payload).unwrap();
            assert!(
                !scene
                    .asset_dependencies()
                    .contains(&AssetProductRef::primary(ogg_id))
            );
            assert_eq!(
                scene.deferred_asset_dependencies(),
                &[AssetProductRef::primary(ogg_id)]
            );
        }

        // Negative 1: LodGroup3d mesh -> Image rejected.
        let mut row = SceneEntity::new(entity_id, "Bad LOD Mesh");
        row.set(&LodGroup3d {
            levels: vec![LodLevel3d {
                max_distance: Some(10.0),
                mesh: png_ref.into(),
                material: None,
            }],
            hysteresis: 0.0,
        })
        .unwrap();
        write_doc(row);
        assert!(matches!(
            cook(),
            Err(DeliveryError::WrongProductKind {
                owner: actual_owner,
                reference,
                expected: NpakEntryKind::Mesh,
                actual: NpakEntryKind::Image,
            }) if actual_owner == owner && reference == png_ref
        ));

        // Negative 2: LodGroup3d material -> Image rejected.
        let mut row = SceneEntity::new(entity_id, "Bad LOD Material");
        row.set(&LodGroup3d {
            levels: vec![LodLevel3d {
                max_distance: Some(10.0),
                mesh: mesh_ref.into(),
                material: Some(png_ref.into()),
            }],
            hysteresis: 0.0,
        })
        .unwrap();
        write_doc(row);
        assert!(matches!(
            cook(),
            Err(DeliveryError::WrongProductKind {
                owner: actual_owner,
                reference,
                expected: NpakEntryKind::Material3d,
                actual: NpakEntryKind::Image,
            }) if actual_owner == owner && reference == png_ref
        ));

        // Negative 3: WorldUi3d Document.asset -> Image rejected.
        let mut row = SceneEntity::new(entity_id, "Bad World UI");
        row.set(&WorldUi3d::from_document(
            png_ref,
            Vec2::ONE,
            WorldUiResolution {
                width: 64,
                height: 64,
            },
        ))
        .unwrap();
        write_doc(row);
        assert!(matches!(
            cook(),
            Err(DeliveryError::WrongProductKind {
                owner: actual_owner,
                reference,
                expected: NpakEntryKind::FretBundle,
                actual: NpakEntryKind::Image,
            }) if actual_owner == owner && reference == png_ref
        ));

        // Negative 4: ParticleEmitter2d texture -> Material rejected.
        let mut row = SceneEntity::new(entity_id, "Bad Particle Texture");
        row.set(
            &ParticleEmitter2d::new(ParticleEmitterConfig {
                texture: Some(material2d_ref),
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        write_doc(row);
        assert!(matches!(
            cook(),
            Err(DeliveryError::WrongProductKind {
                owner: actual_owner,
                reference,
                expected: NpakEntryKind::Image,
                actual: NpakEntryKind::Material2d,
            }) if actual_owner == owner && reference == material2d_ref
        ));

        for field in ["cookie", "normal_map", "specular_roughness_map", "mask_map"] {
            let mut row = SceneEntity::new(entity_id, "Bad Lighting Image");
            let wrong = Some(material2d_ref.into());
            if field == "cookie" {
                row.set(&LocalLightOptics2d {
                    cookie: wrong,
                    ..Default::default()
                })
                .unwrap();
            } else {
                let mut surface = LightSurface2d::default();
                *match field {
                    "normal_map" => &mut surface.normal_map,
                    "specular_roughness_map" => &mut surface.specular_roughness_map,
                    "mask_map" => &mut surface.mask_map,
                    _ => unreachable!(),
                } = wrong;
                row.set(&surface).unwrap();
            }
            write_doc(row);
            assert!(
                matches!(
                    cook(),
                    Err(DeliveryError::WrongProductKind {
                        owner: actual_owner,
                        reference,
                        expected: NpakEntryKind::Image,
                        actual: NpakEntryKind::Material2d,
                    }) if actual_owner == owner && reference == material2d_ref
                ),
                "{field}"
            );
        }

        // Negative 5: AudioStreamPlayer clip -> Image rejected.
        let mut row = SceneEntity::new(entity_id, "Bad Stream Kind");
        row.set(&AudioStreamPlayer::new(png_id)).unwrap();
        write_doc(row);
        assert!(matches!(
            cook(),
            Err(DeliveryError::WrongProductKind {
                owner: actual_owner,
                reference,
                expected: NpakEntryKind::Audio,
                actual: NpakEntryKind::Image,
            }) if actual_owner == owner && reference == png_ref
        ));

        // Negative 6: AudioStreamPlayer clip -> PCM WAV rejected with entity, field, and owner.
        let mut row = SceneEntity::new(entity_id, "Bad Stream Codec");
        row.set(&AudioStreamPlayer::new(wav_id)).unwrap();
        write_doc(row);
        let Err(DeliveryError::Asset { id, message, .. }) = cook() else {
            panic!("expected PCM WAV stream rejection for as_prefab={as_prefab}");
        };
        assert_eq!(id, owner_id);
        assert!(message.contains(&entity_id.to_string()), "{message}");
        assert!(message.contains("clip"), "{message}");
        assert!(message.contains(&owner.to_string()), "{message}");
        assert!(message.contains("Ogg Vorbis"), "{message}");
    }

    // Custom importer emitting a cooked NSCN must run the exact same link & Vorbis checks.
    {
        const CUSTOM_SCENE: &str = "0513a100-1111-7000-8000-000000000046";
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path();
        fixture(project);
        let root = project.join("assets");
        fs::write(root.join("sfx.wav"), minimal_pcm_wav()).unwrap();
        fs::write(
            root.join("sfx.wav.meta"),
            format!(r#"AssetMeta(id: "{WAV}", importer: "nara.audio", settings: ())"#),
        )
        .unwrap();
        fs::write(root.join("generated.custom"), b"gen").unwrap();
        fs::write(
            root.join("generated.custom.meta"),
            format!(
                r#"AssetMeta(id: "{CUSTOM_SCENE}", importer: "fixture.custom_scene", settings: ())"#
            ),
        )
        .unwrap();
        fs::write(
            project.join("nara.toml"),
            format!("[project]\nname = \"CustomScene\"\nversion = \"0.1.0\"\n[delivery]\nscenes = []\nassets = [\"{CUSTOM_SCENE}\"]\n"),
        )
        .unwrap();

        let custom_id: AssetId = CUSTOM_SCENE.parse().unwrap();
        let mut doc = SceneDocument::new(DocumentId::try_from_uuid(custom_id.as_uuid()).unwrap());
        let mut row = SceneEntity::new(entity_id, "Custom Bad Stream");
        row.set(&AudioStreamPlayer::new(wav_id)).unwrap();
        doc.entities.push(row);
        let catalog = ComponentSchemaCatalog::from_components(schemas.clone()).unwrap();
        let cooked_bytes = nara_scene::cook::cook_flattened_scene(&doc, &catalog)
            .unwrap()
            .bytes;

        let mut custom_importers = default_importers().unwrap();
        custom_importers
            .register_adapter("fixture.custom_scene", "1", move |_, context| {
                ImportedBundle::new(
                    ImportedProduct::new(
                        AssetProductRef::primary(context.source_id()),
                        NpakEntryKind::Scene,
                        cooked_bytes.clone(),
                        Vec::new(),
                    ),
                    Vec::new(),
                )
                .map_err(nara_asset::ImportError::adapter)
            })
            .unwrap();
        let Err(DeliveryError::Asset { id, message, .. }) = cook_project_with_importers(
            project,
            ProjectTrust::Untrusted,
            custom_importers,
            || false,
            |_| {},
        ) else {
            panic!("expected custom NSCN importer AudioStreamPlayer WAV rejection");
        };
        assert_eq!(id, custom_id);
        assert!(message.contains("Ogg Vorbis"), "{message}");
    }
}
