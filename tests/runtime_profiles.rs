#[cfg(all(
    not(target_family = "wasm"),
    any(feature = "headless", feature = "2d", feature = "3d")
))]
mod native {
    use nara::prelude::{App, DefaultPlugins, FixedTime};

    #[test]
    fn default_plugins_run_a_fixed_tick() {
        let mut app = App::new();
        app.add_plugins(DefaultPlugins::new("Runtime profile"))
            .unwrap();
        let outcome = app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert_eq!(outcome.exit, None);
        assert_eq!(app.world().resource::<FixedTime>().tick(), 1);
    }

    #[cfg(any(feature = "full-2d", feature = "full-3d"))]
    #[test]
    fn full_profile_exposes_portable_save_storage() {
        use nara::save::{MemorySaveBackend, SaveBackend, SaveCopy, SaveSlotName};

        let backend = MemorySaveBackend::default();
        let slot = SaveSlotName::new("runtime-profile").unwrap();
        let copy = SaveCopy::Primary;
        let bytes = b"portable save";
        backend.write_atomic(slot, copy, bytes).unwrap();
        assert_eq!(backend.read(slot, copy).unwrap(), bytes);
    }

    #[cfg(feature = "3d")]
    #[test]
    fn default_3d_plugins_switch_a_cooked_scene_synchronously() {
        use nara::{
            asset::{
                AssetAppExt, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
                source::{MemoryAssetSource, asset_id_path},
            },
            core::EntityUuid,
            scene::{SceneLoadState, SceneManager, switch_scene_sync},
        };

        let scene = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
        let entity: EntityUuid = "0193a100-1111-7000-8000-000000000002".parse().unwrap();
        let mut bytes = b"NSCN\x01\0\0\0".to_vec();
        bytes.extend(1_u32.to_le_bytes());
        bytes.extend(0_u32.to_le_bytes());
        bytes.extend(&blake3::hash(b"nara.nscn.schema-set.v1\0").as_bytes()[..16]);
        bytes.extend(0_u32.to_le_bytes());
        bytes.extend(entity.as_uuid().into_bytes());
        bytes.extend((-1_i32).to_le_bytes());
        bytes.extend([0; 8]);
        let mut source = MemoryAssetSource::new();
        source.insert(&asset_id_path(scene), bytes).unwrap();

        let mut app = App::new();
        app.add_plugins(DefaultPlugins::new("Cooked scene"))
            .unwrap();
        app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
            RuntimeAssetMode::Cooked,
            source,
            [(scene, NpakEntryKind::Scene)],
        ))
        .unwrap();
        let instance = switch_scene_sync(app.world_mut().unwrap(), scene).unwrap();
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();

        let manager = app.world().resource::<SceneManager>();
        assert_eq!(manager.state(instance), Some(&SceneLoadState::Ready));
        assert!(manager.entities(instance).unwrap().contains_key(&entity));
    }
}

#[cfg(all(
    target_arch = "wasm32",
    target_os = "unknown",
    any(feature = "full-2d", feature = "full-3d")
))]
const _: fn(&str) -> Result<nara::save::WebStorageSaveBackend, nara::save::SaveError> =
    nara::save::WebStorageSaveBackend::new;
