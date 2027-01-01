use std::{fs, path::PathBuf};

use nara_asset::{
    AssetPathScope, AssetScanMode, AssetSourcePath, ImportContext, ImportError, ImportedBundle,
    ImporterRegistry, NAV_MESH_3D_IMPORTER, NpakEntryKind, ProjectAssetDatabase,
    cook::{ImportCache, ImportCacheError},
    source::ProjectAssetSource,
};
use nara_core::{AssetId, identity::try_uuid_v7, vfs::DirAssetSource};

use crate::bake::register_nav_3d_importer;

use super::{bake_recipe_with_scene_overrides, recipe_meta};

struct CacheFixture(PathBuf);

impl CacheFixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("nara-nav-cache-{}", try_uuid_v7().unwrap()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for CacheFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn legacy_cache_cannot_bypass_retired_transform_checks() {
    let fixture = CacheFixture::new();
    let assets = fixture.0.join("assets");
    fs::create_dir(&assets).unwrap();
    let meta = recipe_meta();
    let recipe = br#"(scenes: ["room.scene.ron"])"#;
    fs::write(assets.join("room.nav3d.ron"), recipe).unwrap();
    fs::write(assets.join("room.nav3d.ron.meta"), meta.as_ron()).unwrap();
    let room = "0193f300-657f-7000-8000-000000000051";
    let station: AssetId = "0193f300-657f-7000-8000-000000000052".parse().unwrap();
    let write_scene = |component| {
        fs::write(
            assets.join("room.scene.ron"),
            format!(
                r#"Scene(version: 1, id: "{room}", assets: {{
                "station": (id: "{station}", hint: "station.prefab.ron"),
            }}, entities: [
                (id: "0193f300-657f-7000-8000-000000000053", name: "Deck", components: {{
                    "{component}": (),
                    "nara.Collider3dSource": (half_extents: (4.0, 0.15, 4.0)),
                }}),
                (id: "0193f300-657f-7000-8000-000000000054", name: "Station", prefab: "@station"),
            ])"#
            ),
        )
        .unwrap();
    };
    let write_prefab = |component| {
        fs::write(
            assets.join("station.prefab.ron"),
            format!(
                r#"Prefab(version: 1, id: "{station}", entities: [
                (id: "0193f300-657f-7000-8000-000000000055", name: "Station", components: {{
                    "{component}": (),
                }}),
            ])"#
            ),
        )
        .unwrap();
    };
    fs::write(
        assets.join("station.prefab.ron.meta"),
        format!(r#"AssetMeta(id: "{station}", importer: "nara.prefab", settings: ())"#),
    )
    .unwrap();
    write_scene("nara.Transform2d");
    write_prefab("nara.Transform3d");
    let root = AssetSourcePath::new("assets").unwrap();
    let database = ProjectAssetDatabase::scan(
        &fixture.0,
        std::slice::from_ref(&root),
        AssetScanMode::Discover,
    )
    .unwrap();
    let source = DirAssetSource::new(&fixture.0).unwrap();
    let asset_source = ProjectAssetSource::new(&source, &database);
    let context = || {
        ImportContext::new(&meta, "test")
            .with_project_source(&asset_source, AssetPathScope::under(root.clone()))
    };
    let cache = ImportCache::new(&fixture.0).unwrap();

    // Seed a real pre-HODXBN cache hit using the geometry that legacy transforms left at identity.
    let mut legacy = ImporterRegistry::default();
    legacy
        .register_adapter(NAV_MESH_3D_IMPORTER, "nara.nav-mesh-3d.nnav.v1", move |_, ctx| {
            ctx.dependency_io()
                .unwrap()
                .read_path("room.scene.ron", 4096)
                .map_err(ImportError::adapter)?;
            ctx.read_dependency_source(station, 4096)?;
            let geometry = br#"(geometry: [Cuboid(center: (0.0, 0.0, 0.0), half_extents: (4.0, 0.15, 4.0))])"#;
            let mesh = bake_recipe_with_scene_overrides(geometry, ctx, &[])?;
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::NavMesh3d,
                mesh.encode_cooked(),
                Vec::new(),
            ))
        })
        .unwrap();
    let (stale, hit) = cache
        .get_or_import_bundle(&legacy, recipe, &context())
        .unwrap();
    assert!(!hit);
    assert_eq!(
        cache
            .get_or_import_bundle(&legacy, recipe, &context())
            .unwrap(),
        (stale, true)
    );

    let mut current = ImporterRegistry::default();
    register_nav_3d_importer(&mut current).unwrap();
    assert_eq!(
        current.get(NAV_MESH_3D_IMPORTER).unwrap().version(),
        "nara.nav-mesh-3d.hodxbn.v1.1"
    );
    let bake = || cache.get_or_import_bundle(&current, recipe, &context());
    let assert_rejected = |document: &str, retired: &str| {
        let error = bake().unwrap_err();
        let message = error.to_string();
        assert!(matches!(error, ImportCacheError::Produce(_)), "{error}");
        for expected in [document, retired, "use 'nara.Transform' and recook"] {
            assert!(message.contains(expected), "{message}");
        }
    };
    assert_rejected(room, "nara.Transform2d");
    write_scene("nara.Transform");
    let prefab_id = station.to_string();
    assert_rejected(&prefab_id, "nara.Transform3d");
    write_prefab("nara.Transform");
    let (baked, hit) = bake().unwrap();
    assert!(!hit);
    assert_eq!(bake().unwrap(), (baked, true));
    write_prefab("nara.Transform3d");
    assert_rejected(&prefab_id, "nara.Transform3d");
}

#[test]
fn zero_step_recipe_misses_the_previous_hodxbn_cache_once() {
    let fixture = CacheFixture::new();
    let cache = ImportCache::new(&fixture.0).unwrap();
    let meta = recipe_meta();
    let context = ImportContext::new(&meta, "test");
    let recipe = br#"(
        settings: (max_step_height: 0.0),
        geometry: [Cuboid(center: (0.0, 0.0, 0.0), half_extents: (4.0, 0.15, 4.0))],
    )"#;
    let mut previous = ImporterRegistry::default();
    previous
        .register_adapter(
            NAV_MESH_3D_IMPORTER,
            "nara.nav-mesh-3d.hodxbn.v1",
            |bytes, ctx| {
                let mesh = bake_recipe_with_scene_overrides(bytes, ctx, &[])?;
                Ok(ImportedBundle::primary_only(
                    ctx.source_id(),
                    NpakEntryKind::NavMesh3d,
                    mesh.encode_cooked(),
                    Vec::new(),
                ))
            },
        )
        .unwrap();
    let import = |registry| {
        cache
            .get_or_import_bundle(registry, recipe, &context)
            .unwrap()
    };
    let (old, hit) = import(&previous);
    assert!(!hit);
    assert_eq!(import(&previous), (old, true));
    let mut current = ImporterRegistry::default();
    register_nav_3d_importer(&mut current).unwrap();
    let (bundle, hit) = import(&current);
    assert!(!hit);
    let mesh = nara_nav::NavMesh3dAsset::from_cooked(&bundle.primary().bytes).unwrap();
    assert_eq!(
        mesh.agent_profile().max_climb().to_bits(),
        0.0_f64.to_bits()
    );
    assert_eq!(import(&current), (bundle, true));
}
