#[cfg(all(
    not(target_family = "wasm"),
    any(feature = "headless", feature = "2d", feature = "3d")
))]
mod native {
    use nara::prelude::{App, DefaultPlugins, FixedTime};

    #[test]
    fn default_plugins_run_a_fixed_tick() {
        let mut app = App::new();
        app.add_plugins(DefaultPlugins::headless()).unwrap();
        let outcome = app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert_eq!(outcome.exit, None);
        assert_eq!(app.world().resource::<FixedTime>().tick(), 1);
    }

    #[cfg(not(all(feature = "desktop-winit", feature = "render-wgpu")))]
    #[test]
    fn default_plugins_new_requires_window_and_render_features() {
        let mut app = App::new();
        let error = app
            .add_plugins(DefaultPlugins::new("Runtime profile"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("desktop-winit") && error.contains("DefaultPlugins::headless()"),
            "unexpected error: {error}"
        );
    }

    #[cfg(any(feature = "full-2d", feature = "full-3d"))]
    #[test]
    fn full_profile_exposes_portable_save_storage() {
        use nara::{
            prelude::{Component, Schema},
            save::{MemorySaveBackend, SaveOperationId, SavePersistence, SaveSlotKey, SaveStore},
        };

        #[derive(Component, Schema)]
        #[schema(id = "runtime-profile.Checkpoint", version = 1)]
        struct Checkpoint {
            count: u16,
        }

        let store = SaveStore::with_backend(MemorySaveBackend::default());
        let key = SaveSlotKey::new("runtime-profile").unwrap();
        nara::tasks::block_on(async {
            let baseline = store.load_async::<Checkpoint>(&key).await.unwrap();
            assert_eq!(
                baseline.capabilities.cross_session_persistence,
                SavePersistence::Ephemeral
            );
            let receipt = store
                .commit_async(
                    &key,
                    baseline.revision,
                    SaveOperationId(1),
                    &Checkpoint { count: 5 },
                )
                .await
                .unwrap();
            let loaded = store.load_async::<Checkpoint>(&key).await.unwrap();
            assert_eq!(loaded.revision, Some(receipt.revision));
            assert_eq!(loaded.value.unwrap().count, 5);
            assert_eq!(
                store
                    .inspect_operation_async(&key, receipt.operation_id)
                    .await
                    .unwrap(),
                Some(receipt)
            );
        });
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
        bytes.extend(0_u32.to_le_bytes());
        bytes.extend(entity.as_uuid().into_bytes());
        bytes.extend((-1_i32).to_le_bytes());
        bytes.extend([0; 8]);
        let mut source = MemoryAssetSource::new();
        source.insert(&asset_id_path(scene), bytes).unwrap();

        let mut app = App::new();
        app.add_plugins(DefaultPlugins::headless()).unwrap();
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
const _: fn(
    nara::core::DocumentId,
    &str,
) -> Result<nara::scene::save::IndexedDbSaveBackend, nara::save::SaveError> =
    nara::save::IndexedDbSaveBackend::new;

#[cfg(all(
    target_arch = "wasm32",
    target_os = "unknown",
    any(feature = "full-2d", feature = "full-3d")
))]
const _: () = {
    use nara::{
        prelude::App,
        save::{ResilientWebSaveBackend, WebSaveStatus, install_web_save_backend},
    };

    async fn install(
        mut app: App,
        project: nara::core::DocumentId,
    ) -> Result<App, nara::save::WebSaveInstallError> {
        let status: WebSaveStatus = install_web_save_backend(&mut app, project, "campaign").await?;
        assert_eq!(
            app.world().resource::<ResilientWebSaveBackend>().kind(),
            status.kind()
        );
        assert_eq!(
            app.world().resource::<WebSaveStatus>().kind(),
            status.kind()
        );
        Ok(app)
    }
    let _ = install;
};
