use std::{fmt::Write, fs, time::Duration};

use nara_app::{App, FixedTime};
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetProductRef, NpakEntryKind, RuntimeAssetSource,
    cooked::NpakArchive,
    model::{MeshAsset, ModelAsset, named_mesh_product},
};
use nara_cook::{delivery::cook_project, process::ProjectTrust};
use nara_core::Vec3;
use nara_import_baozi::optimize::{
    convex_collision_kind, convex_collision_product, decode_convex_hulls, lod_mesh_product,
};
use nara_physics3d::{Physics3dPlugin, PhysicsQueryFilter3d, PhysicsWorld3d};
use nara_reflect::ComponentRegistryPlugin;
use nara_scene::{SceneManager, ScenePlugin, switch_scene_sync};
use serde_json::json;

const MODEL: &str = "0193a100-1111-7000-8000-000000000281";

#[test]
fn cook_publishes_configured_lods_and_convex_collision_and_rekeys_the_cache() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(
        root.join("nara.toml"),
        format!(
            "[project]\nname='Geometry Cook'\nversion='0.1.0'\n[delivery]\nassets=['{MODEL}']\n"
        ),
    )
    .unwrap();
    let side = 12_u16;
    let mut source = String::new();
    for y in 0..=side {
        for x in 0..=side {
            let z = f32::from(x) * f32::from(y) * 0.0005;
            writeln!(source, "v {x} {y} {z}").unwrap();
        }
    }
    for y in 0..side {
        for x in 0..side {
            let a = 1 + y * (side + 1) + x;
            let b = a + 1;
            let c = a + side + 1;
            let d = c + 1;
            writeln!(source, "f {a} {b} {d}\nf {a} {d} {c}").unwrap();
        }
    }
    fs::write(root.join("assets/terrain.obj"), source).unwrap();
    let configure = |settings: &str| {
        fs::write(
            root.join("assets/terrain.obj.meta"),
            format!("AssetMeta(id:\"{MODEL}\", importer:\"nara.baozi\", settings:{settings})"),
        )
        .unwrap();
    };
    let cook = || cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let inspect = |archive: &NpakArchive| {
        let model = ModelAsset::from_cooked(
            &archive
                .read_product_kind(
                    AssetProductRef::primary(MODEL.parse().unwrap()),
                    NpakEntryKind::Model,
                )
                .unwrap(),
        )
        .unwrap();
        let primitive = model
            .nodes()
            .iter()
            .flat_map(|node| &node.primitives)
            .next()
            .unwrap();
        (primitive.mesh, primitive.lods(&model).to_vec())
    };
    configure("()");
    let standard = cook();
    assert_eq!(standard.cache_misses, 1);
    let plain = NpakArchive::open(standard.archive).unwrap();
    let (mesh, bands) = inspect(&plain);
    assert!(bands.is_empty());
    let lod = lod_mesh_product(mesh, 0);
    let collision = convex_collision_product(mesh);
    assert!(plain.read_product_kind(lod, NpakEntryKind::Mesh).is_err());
    assert!(
        plain
            .read_product_kind(collision, convex_collision_kind())
            .is_err()
    );
    drop(plain);
    for (ratios, level_counts) in [
        (
            "[(target_triangle_ratio:0.5), (target_triangle_ratio:0.25)]",
            [144, 72],
        ),
        (
            "[(target_triangle_ratio:0.75), (target_triangle_ratio:0.5)]",
            [216, 144],
        ),
    ] {
        configure(&format!(
            "(geometry:(vertex_cache:true, auto_lod:{ratios}, vhacd:Some((resolution:16, max_convex_hulls:2))))"
        ));
        let cold = cook();
        assert_eq!((cold.cache_hits, cold.cache_misses), (0, 1));
        let bytes = fs::read(&cold.archive).unwrap();
        let archive = NpakArchive::open(&cold.archive).unwrap();
        let (base, bands) = inspect(&archive);
        assert_eq!(base, mesh);
        assert_eq!(bands.len(), 3);
        assert_eq!((bands[0].mesh, bands[0].triangle_count), (mesh, 288));
        assert!(
            bands
                .windows(2)
                .all(|w| w[0].triangle_count > w[1].triangle_count)
        );
        assert!(bands[0].max_distance.unwrap() < bands[1].max_distance.unwrap());
        assert_eq!(bands[2].max_distance, None);
        assert!(
            bands
                .iter()
                .all(|b| b.bounds.is_some() && b.geometric_error.is_finite())
        );
        for (level, triangles) in level_counts.into_iter().enumerate() {
            assert_eq!(bands[level + 1].mesh, lod_mesh_product(mesh, level));
            assert_eq!(bands[level + 1].triangle_count as usize, triangles);
            let bytes = archive
                .read_product_kind(lod_mesh_product(mesh, level), NpakEntryKind::Mesh)
                .unwrap();
            let simplified = MeshAsset::from_cooked(&bytes).unwrap();
            assert_eq!(simplified.indices().len() / 3, triangles);
        }
        let hulls = decode_convex_hulls(
            &archive
                .read_product_kind(collision, convex_collision_kind())
                .unwrap(),
        )
        .unwrap();
        assert!(!hulls.is_empty() && hulls.iter().all(|hull| hull.is_convex()));
        drop(archive);
        let warm = cook();
        assert_eq!((warm.cache_hits, warm.cache_misses), (1, 0));
        assert_eq!(fs::read(&warm.archive).unwrap(), bytes);
    }
}

#[test]
fn cooked_multi_material_cube_loads_as_solid_compounds_through_both_sources() {
    const SCENE: &str = "0193a100-1111-7000-8000-000000000282";
    const DIRECT_ENTITY: &str = "0193a100-1111-7000-8000-000000000283";
    const MODEL_ENTITY: &str = "0193a100-1111-7000-8000-000000000284";
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        root.join("nara.toml"),
        format!(
            "[project]\nname='Collision Cook'\nversion='0.1.0'\n[delivery]\nscenes=['{SCENE}']\n"
        ),
    )
    .unwrap();
    fs::write(assets.join("cube.glb"), six_material_cube()).unwrap();
    fs::write(
        assets.join("cube.glb.meta"),
        format!(r#"AssetMeta(id: "{MODEL}", importer: "nara.baozi", settings: (geometry: (vhacd: Some((resolution: 16, max_convex_hulls: 1)))))"#),
    )
    .unwrap();
    let model_id = MODEL.parse().unwrap();
    let collision = convex_collision_product(named_mesh_product(model_id, "Cube", 0).unwrap());
    fs::write(
        assets.join("collision.scene.ron"),
        format!(
            r#"Scene(version: 1, id: "{SCENE}", entities: [
                (id: "{DIRECT_ENTITY}", name: "Hull product", components: {{
                    "nara.Transform3d": (scale: (2.0, 1.0, 1.0)),
                    "nara.Collider3dSource": (shape: "convex_hull_set", mesh: "product:{collision}"),
                }}),
                (id: "{MODEL_ENTITY}", name: "Model collider", components: {{
                    "nara.Transform3d": (translation: (10.0, 0.0, 0.0), scale: (2.0, 1.0, 1.0)),
                    "nara.ModelScene3dSource": (model: "{MODEL}", collider: "convex_hull_set"),
                }}),
            ])"#
        ),
    )
    .unwrap();
    fs::write(
        assets.join("collision.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{SCENE}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();

    let cooked = cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let archive = NpakArchive::open(&cooked.archive).unwrap();
    let model =
        ModelAsset::from_cooked(&archive.read_kind(model_id, NpakEntryKind::Model).unwrap())
            .unwrap();
    let cube = model
        .nodes()
        .iter()
        .find(|node| node.primitives.len() == 6)
        .unwrap();
    assert_eq!(cube.convex_hull_product(), Some(collision));
    let lines = model
        .nodes()
        .iter()
        .find(|node| node.name == "Drawn lines")
        .unwrap();
    assert!(
        archive
            .read_product_kind(
                lines.convex_hull_product().unwrap(),
                convex_collision_kind()
            )
            .is_err()
    );
    let mut model_point = Vec3::new(0.875, 0.0, 0.0);
    let mut node = Some(cube);
    while let Some(current) = node {
        model_point = current.local_transform.transform_point3(model_point);
        node = current.parent.map(|index| &model.nodes()[index as usize]);
    }
    model_point = Vec3::new(10.0, 0.0, 0.0) + Vec3::new(2.0, 1.0, 1.0) * model_point;
    let bytes = archive
        .read_product_kind(collision, convex_collision_kind())
        .unwrap();
    assert!(bytes.starts_with(b"NCVX"));
    let hulls = decode_convex_hulls(&bytes).unwrap();
    assert_eq!(hulls.len(), 1);
    assert!(hulls[0].volume >= 8.0, "{:?}", hulls[0].bounds);

    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        Physics3dPlugin,
    ))
    .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak(&cooked.archive).unwrap())
        .unwrap();
    let instance = switch_scene_sync(app.world_mut().unwrap(), SCENE.parse().unwrap()).unwrap();
    let entities = app
        .world()
        .resource::<SceneManager>()
        .entities(instance)
        .unwrap();
    let direct = entities[&DIRECT_ENTITY.parse().unwrap()];
    let model = entities[&MODEL_ENTITY.parse().unwrap()];
    super::update_until(
        &mut app,
        Some(FixedTime::DEFAULT_TIMESTEP),
        Duration::from_secs(5),
        "cooked colliders did not load",
        |app| {
            app.world()
                .resource::<PhysicsWorld3d>()
                .compound_colliders()
                .count()
                == 2
        },
    );
    let physics = app.world().resource::<PhysicsWorld3d>();
    for (point, entity) in [(Vec3::new(1.75, 0.0, 0.0), direct), (model_point, model)] {
        let projection = physics
            .project_point(point, true, PhysicsQueryFilter3d::default())
            .unwrap()
            .unwrap();
        assert_eq!(projection.entity, entity);
        assert!(
            projection.is_inside && projection.distance <= 1e-5,
            "{projection:?}"
        );
    }
}

fn six_material_cube() -> Vec<u8> {
    let vertices: [[f32; 3]; 8] = [
        [-1.0, -1.0, -1.0],
        [1.0, -1.0, -1.0],
        [1.0, 1.0, -1.0],
        [-1.0, 1.0, -1.0],
        [-1.0, -1.0, 1.0],
        [1.0, -1.0, 1.0],
        [1.0, 1.0, 1.0],
        [-1.0, 1.0, 1.0],
    ];
    let faces: [[u16; 4]; 6] = [
        [0, 3, 2, 1],
        [4, 5, 6, 7],
        [0, 1, 5, 4],
        [3, 7, 6, 2],
        [0, 4, 7, 3],
        [1, 2, 6, 5],
    ];
    let mut bin: Vec<_> = vertices
        .into_iter()
        .flatten()
        .flat_map(f32::to_le_bytes)
        .collect();
    let mut views = vec![json!({"buffer": 0, "byteLength": bin.len(), "target": 34962})];
    let mut accessors = vec![json!({
        "bufferView": 0, "componentType": 5126, "count": vertices.len(), "type": "VEC3",
        "min": [-1.0, -1.0, -1.0], "max": [1.0, 1.0, 1.0],
    })];
    let mut primitives = Vec::new();
    let mut materials = Vec::new();
    for (index, [first, second, third, fourth]) in faces.into_iter().enumerate() {
        let offset = bin.len();
        bin.extend(
            [first, second, third, first, third, fourth]
                .into_iter()
                .flat_map(u16::to_le_bytes),
        );
        views.push(json!({"buffer": 0, "byteOffset": offset, "byteLength": 12, "target": 34963}));
        accessors.push(
            json!({"bufferView": index + 1, "componentType": 5123, "count": 6, "type": "SCALAR"}),
        );
        primitives
            .push(json!({"attributes": {"POSITION": 0}, "indices": index + 1, "material": index}));
        materials.push(json!({"name": format!("Face {index}")}));
    }
    let mut document = serde_json::to_vec(&json!({
        "asset": {"version": "2.0"}, "scene": 0, "scenes": [{"nodes": [0]}],
        "nodes": [
            {"translation": [2.0, 0.0, 0.0], "children": [1, 2]},
            {"mesh": 0, "translation": [0.0, 0.5, 0.0]},
            {"mesh": 1, "name": "Drawn lines"},
        ],
        "meshes": [
            {"name": "Cube", "primitives": primitives},
            {"primitives": [{"mode": 1, "attributes": {"POSITION": 0}}]},
        ],
        "materials": materials,
        "buffers": [{"byteLength": bin.len()}], "bufferViews": views, "accessors": accessors,
    }))
    .unwrap();
    document.resize(document.len().next_multiple_of(4), b' ');
    let mut glb = b"glTF\x02\0\0\0".to_vec();
    glb.extend(
        u32::try_from(28 + document.len() + bin.len())
            .unwrap()
            .to_le_bytes(),
    );
    for (kind, chunk) in [(b"JSON", document), (b"BIN\0", bin)] {
        glb.extend(u32::try_from(chunk.len()).unwrap().to_le_bytes());
        glb.extend(kind);
        glb.extend(chunk);
    }
    glb
}

#[test]
fn gltf_cook_requires_exact_extension_opt_in_and_preserves_cutout_and_dual_uv() {
    use nara_asset::model::{AlphaMode, Material3dAsset, TextureUvSet};
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(
        root.join("nara.toml"),
        format!("[project]\nname='Panel Cook'\nversion='0.1.0'\n[delivery]\nassets=['{MODEL}']\n"),
    )
    .unwrap();
    let gltf = json!({
        "asset":{"version":"2.0"},"scene":0,"scenes":[{"nodes":[0]}],"nodes":[{"name":"Robot","mesh":0}],
        "buffers":[{"byteLength":60,"uri":"data:application/octet-stream;base64,AAAAAAAAAAAAAAAAAACAPwAAAAAAAAAAAAAAAAAAgD8AAAAAAAAAPgAAwD4AAGA/AADAPgAAAD4AAGA/"}],
        "bufferViews":[{"buffer":0,"byteLength":36},{"buffer":0,"byteOffset":36,"byteLength":24}],
        "accessors":[{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]},{"bufferView":1,"componentType":5126,"count":3,"type":"VEC2"}],
        "meshes":[{"primitives":[{"attributes":{"POSITION":0,"TEXCOORD_0":1,"TEXCOORD_1":1},"material":0}]}],
        "extensionsUsed":["KHR_materials_specular"],
        "materials":[{"name":"Panel","extensions":{"KHR_materials_specular":{"specularFactor":0.3}},"alphaMode":"MASK","alphaCutoff":0.4,"pbrMetallicRoughness":{"baseColorTexture":{"index":0}},"normalTexture":{"index":0,"texCoord":1}}],
        "textures":[{"source":0}],"images":[{"uri":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNoaPj/HwAGggL/s75RMwAAAABJRU5ErkJggg=="}]
    });
    fs::write(root.join("assets/robot.gltf"), gltf.to_string()).unwrap();
    let cook = |settings: &str| {
        fs::write(
            root.join("assets/robot.gltf.meta"),
            format!(r#"AssetMeta(id:"{MODEL}",importer:"nara.baozi",settings:{settings})"#),
        )
        .unwrap();
        cook_project(root, ProjectTrust::Untrusted, || false, |_| {})
    };
    let strict = || {
        for settings in [
            "()",
            r#"(compatibility:AllowExplicitDegradation(extensions:["KHR_materials_iridescence"]))"#,
        ] {
            let error = cook(settings)
                .expect_err("specular needs explicit opt-in")
                .to_string();
            for part in [
                "robot.gltf",
                "primitive 0",
                "material:name:Panel",
                "KHR_materials_specular",
            ] {
                assert!(error.contains(part), "{error}");
            }
        }
    };
    strict();
    let output =
        cook(r#"(compatibility:AllowExplicitDegradation(extensions:["KHR_materials_specular"]))"#)
            .unwrap();
    let archive = NpakArchive::open(output.archive).unwrap();
    let model = ModelAsset::from_cooked(
        &archive
            .read_kind(MODEL.parse().unwrap(), NpakEntryKind::Model)
            .unwrap(),
    )
    .unwrap();
    let draw = model
        .nodes()
        .iter()
        .flat_map(|n| &n.primitives)
        .next()
        .unwrap();
    let material = Material3dAsset::from_cooked(
        &archive
            .read_product_kind(draw.material.unwrap(), NpakEntryKind::Material3d)
            .unwrap(),
    )
    .unwrap();
    let d = material.descriptor();
    assert_eq!(d.alpha_mode, AlphaMode::Mask { cutoff: 0.4 });
    let normal = d.normal_texture.as_ref().unwrap();
    assert_eq!(normal.uv_set, TextureUvSet::Uv1);
    assert_ne!(
        normal.texture.product_ref(),
        d.base_color_texture.as_ref().unwrap().texture.product_ref()
    );
    drop(archive);
    strict();
}
