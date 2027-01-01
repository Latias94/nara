use super::*;
use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use nara_asset::{ImporterRegistry, cook::ImportCache};

fn registry() -> ImporterRegistry {
    let mut registry = ImporterRegistry::default();
    crate::register(&mut registry).unwrap();
    registry
}
fn png(size: u32) -> Vec<u8> {
    let mut out = vec![];
    PngEncoder::new(&mut out)
        .write_image(
            &vec![0; (size * size) as usize],
            size,
            size,
            ExtendedColorType::L8,
        )
        .unwrap();
    out
}
fn triangle(nodes: &str, primitives: &str, materials: &str, image: &[u8]) -> Vec<u8> {
    let mut data: Vec<u8> = [0., 0., 0., 1., 0., 0., 0., 1., 0., 0., 0., 1., 0., 0., 1.]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect();
    let extra = if image.is_empty() {
        String::new()
    } else {
        data.extend(image);
        format!(
            r#",{{"buffer":0,"byteOffset":60,"byteLength":{}}}"#,
            image.len()
        )
    };
    let textures = if image.is_empty() {
        ""
    } else {
        r#""textures":[{"source":0}],"images":[{"bufferView":2,"mimeType":"image/png"}],"#
    };
    let json = format!(
        r#"{{"asset":{{"version":"2.0"}},"scene":0,"scenes":[{{"nodes":[0]}}],"nodes":[{nodes}],
 "buffers":[{{"byteLength":{}}}],"bufferViews":[{{"buffer":0,"byteLength":36}},{{"buffer":0,"byteOffset":36,"byteLength":24}}{extra}],
 "accessors":[{{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]}},{{"bufferView":1,"componentType":5126,"count":3,"type":"VEC2"}}],
 {textures}"extensionsUsed":["KHR_materials_specular"],"materials":[{materials}],"meshes":[{{"primitives":[{primitives}]}}]}}"#,
        data.len()
    );
    data.resize(data.len().next_multiple_of(4), 0);
    glb(json.as_bytes(), data)
}
#[test]
fn nested_scale_overflow_has_identical_admission() {
    let bytes = triangle(
        r#"{"children":[1],"scale":[1e20,1e20,1e20]},{"mesh":0,"scale":[1e20,1e20,1e20]}"#,
        r#"{"attributes":{"POSITION":0}}"#,
        "{}",
        &[],
    );
    let path = AssetSourcePath::new("model.glb").unwrap();
    let meta = meta();
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);
    let reason = registry().import(&bytes, &ctx).unwrap_err().to_string();
    assert_eq!(
        reason,
        import_with_report(&bytes, &ctx).unwrap_err().to_string()
    );
    assert!(reason.contains("non-finite"), "{reason}");
}
#[test]
fn explicit_degradation_survives_full_sample_buffer() {
    let mut primitives = vec![r#"{"attributes":{"POSITION":0},"material":0}"#; 8200];
    primitives.push(r#"{"attributes":{"POSITION":0},"material":1}"#);
    let bytes = triangle(
        r#"{"mesh":0}"#,
        &primitives.join(","),
        r#"{"pbrMetallicRoughness":{"baseColorTexture":{"index":0}}},{"extensions":{"KHR_materials_specular":{"specularFactor":0.5}}}"#,
        &png(1),
    );
    let path = AssetSourcePath::new("many.glb").unwrap();
    let meta=AssetMeta::from_ron(r#"(id:"036d94a6-5967-11ed-aebe-0242ac120002",importer:"nara.baozi",settings:(compatibility:AllowExplicitDegradation(extensions:["KHR_materials_specular"])))"#).unwrap();
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);
    let detailed = import_with_report(&bytes, &ctx).unwrap();
    assert_eq!(detailed.preflight.applied_degradations.len(), 1);
    assert!(detailed.preflight.findings.len() > 8192);
    assert_eq!(registry().import(&bytes, &ctx).unwrap(), detailed.bundle);
}
#[test]
fn v3_cache_cannot_admit_ktx2_view_straddling_bin_padding() {
    let json = br#"{
        "asset":{"version":"2.0"},"scene":0,"scenes":[{"nodes":[0]}],"nodes":[{"mesh":0}],
        "meshes":[{"primitives":[{"attributes":{"POSITION":0}}]}],
        "buffers":[{"byteLength":37}],
        "bufferViews":[{"buffer":0,"byteLength":36},{"buffer":0,"byteOffset":36,"byteLength":4}],
        "accessors":[{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]}],
        "images":[{"bufferView":1,"mimeType":"image/ktx2"}]
    }"#;
    let mut bin: Vec<_> = [0., 0., 0., 1., 0., 0., 0., 1., 0.]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect();
    bin.extend([0xab, 0, 0, 0]);
    let bytes = glb(json, bin);
    let path = AssetSourcePath::new("padding.glb").unwrap();
    let meta = meta();
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);
    let mut old = ImporterRegistry::new();
    // The unused image did not contribute to the v3 triangle bundle.
    old.register_adapter(crate::IMPORTER_ID, "nara.baozi.v3+baozi-0.4.0", |_, ctx| {
        let mesh = triangle(
            r#"{"mesh":0}"#,
            r#"{"attributes":{"POSITION":0}}"#,
            "{}",
            &[],
        );
        registry().import(&mesh, ctx)
    })
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(temp.path()).unwrap();
    assert!(!cache.get_or_import_bundle(&old, &bytes, &ctx).unwrap().1);
    assert!(cache.get_or_import_bundle(&old, &bytes, &ctx).unwrap().1);
    let current = registry();
    let cold = current.import(&bytes, &ctx).unwrap_err().to_string();
    assert!(cold.contains("truncated KTX2 buffer view"), "{cold}");
    let warm = cache
        .get_or_import_bundle(&current, &bytes, &ctx)
        .unwrap_err()
        .to_string();
    assert!(warm.contains(&cold), "{warm}");
}

#[test]
fn v1_cache_cannot_bypass_cumulative_budget() {
    let materials=(1..=25).map(|i|format!(r#"{{"alphaMode":"MASK","alphaCutoff":{},"pbrMetallicRoughness":{{"baseColorTexture":{{"index":0}}}}}}"#,i as f32/32.)).collect::<Vec<_>>().join(",");
    let primitives = (0..25)
        .map(|i| format!(r#"{{"attributes":{{"POSITION":0,"TEXCOORD_0":1}},"material":{i}}}"#))
        .collect::<Vec<_>>()
        .join(",");
    let bytes = triangle(r#"{"mesh":0}"#, &primitives, &materials, &png(2048));
    let path = AssetSourcePath::new("masks.glb").unwrap();
    let meta = meta();
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);
    let mut old = ImporterRegistry::default();
    old.register_adapter(crate::IMPORTER_ID, "nara.baozi.v1+baozi-0.4.0", |_, ctx| {
        Ok(ImportedBundle::primary_only(
            ctx.source_id(),
            NpakEntryKind::Model,
            vec![1],
            vec![],
        ))
    })
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(temp.path()).unwrap();
    assert!(!cache.get_or_import_bundle(&old, &bytes, &ctx).unwrap().1);
    assert!(cache.get_or_import_bundle(&old, &bytes, &ctx).unwrap().1);
    let current = registry();
    assert_eq!(
        current.resolve(&meta).unwrap().version(),
        "nara.baozi.v4+baozi-0.4.0"
    );
    let Err(error) = current.import(&bytes, &ctx) else {
        panic!("25 mask products must exceed the image budget");
    };
    let cold = error.to_string();
    assert!(
        cold.contains("cumulative artifact budget of 536870912"),
        "{cold}"
    );
    assert_eq!(
        crate::preflight_model_source(&bytes, &ctx)
            .unwrap_err()
            .to_string(),
        cold
    );
    let warm = cache
        .get_or_import_bundle(&current, &bytes, &ctx)
        .unwrap_err()
        .to_string();
    assert!(warm.contains(&cold), "{warm}");
}
#[test]
fn obj_seven_large_images_fail_before_encoding() {
    use nara_asset::{
        AssetPathScope, AssetScanMode, ProjectAssetDatabase, source::ProjectAssetSource,
    };
    use std::fs;
    let dir = tempfile::tempdir().unwrap();
    let assets = dir.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let image = png(4095);
    let mut obj =
        String::from("mtllib colors.mtl\nv 0 0 0\nv 1 0 0\nv 0 1 0\nvt 0 0\nvt 1 0\nvt 0 1\n");
    let mut mtl = String::new();
    for i in 0..7 {
        obj += &format!("usemtl paint{i}\nf 1/1 2/2 3/3\n");
        mtl += &format!("newmtl paint{i}\nKd 1 1 1\nmap_Kd paint{i}.png\n");
        fs::write(assets.join(format!("paint{i}.png")), &image).unwrap();
    }
    let meta = meta();
    fs::write(assets.join("panel.obj"), &obj).unwrap();
    fs::write(assets.join("panel.obj.meta"), meta.as_ron()).unwrap();
    fs::write(assets.join("colors.mtl"), mtl).unwrap();
    let scope = AssetSourcePath::new("assets").unwrap();
    let db = ProjectAssetDatabase::scan(
        dir.path(),
        std::slice::from_ref(&scope),
        AssetScanMode::Discover,
    )
    .unwrap();
    let directory = nara_core::vfs::DirAssetSource::new(dir.path()).unwrap();
    let source = ProjectAssetSource::new(&directory, &db);
    let ctx =
        ImportContext::new(&meta, "pc").with_project_source(&source, AssetPathScope::under(scope));
    let reason = crate::preflight_model_source(obj.as_bytes(), &ctx)
        .unwrap_err()
        .to_string();
    assert!(reason.contains("cumulative artifact budget"), "{reason}");
    assert_eq!(
        reason,
        registry()
            .import(obj.as_bytes(), &ctx)
            .unwrap_err()
            .to_string()
    );
}
#[test]
fn zero_weight_leaf_with_1400_keys_does_not_resample_mesh() {
    let mut bin = vec![];
    for i in 0..33334 {
        let x = i as f32 * 2.;
        bin.extend(
            [x, 0., 0., x + 1., 0., 0., x, 1., 0.]
                .into_iter()
                .flat_map(f32::to_le_bytes),
        );
    }
    bin.extend([0u8, 1, 0, 0].repeat(100002));
    bin.extend(
        [1., 0., 0., 0.]
            .repeat(100002)
            .into_iter()
            .flat_map(f32::to_le_bytes),
    );
    bin.extend((0..1400).flat_map(|i| (i as f32).to_le_bytes()));
    bin.extend(
        (0..1400)
            .flat_map(|i| [i as f32, 0., 0.])
            .flat_map(f32::to_le_bytes),
    );
    assert_eq!(bin.len(), 3222464);
    let bytes=glb(br#"{"asset":{"version":"2.0"},"scene":0,"scenes":[{"nodes":[0,1]}],"nodes":[{"mesh":0,"skin":0},{"name":"Root","children":[2]},{"name":"Leaf"}],"skins":[{"joints":[1,2],"skeleton":1}],
 "buffers":[{"byteLength":3222464}],"bufferViews":[{"buffer":0,"byteLength":1200024},{"buffer":0,"byteOffset":1200024,"byteLength":400008,"byteStride":4},{"buffer":0,"byteOffset":1600032,"byteLength":1600032},{"buffer":0,"byteOffset":3200064,"byteLength":5600},{"buffer":0,"byteOffset":3205664,"byteLength":16800}],
 "accessors":[{"bufferView":0,"componentType":5126,"count":100002,"type":"VEC3","min":[0,0,0],"max":[66667,1,0]},{"bufferView":1,"componentType":5121,"count":100002,"type":"VEC4"},{"bufferView":2,"componentType":5126,"count":100002,"type":"VEC4"},{"bufferView":3,"componentType":5126,"count":1400,"type":"SCALAR","min":[0],"max":[1399]},{"bufferView":4,"componentType":5126,"count":1400,"type":"VEC3"}],
 "animations":[{"samplers":[{"input":3,"output":4}],"channels":[{"sampler":0,"target":{"node":2,"path":"translation"}}]}],
 "meshes":[{"primitives":[{"attributes":{"POSITION":0,"JOINTS_0":1,"WEIGHTS_0":2}}]}]}"#,bin);
    let report = import_report("skin.glb", &bytes);
    assert!(report.rest_bounds.is_some());
    assert_eq!(report.animations[0].sampled_bounds, report.rest_bounds);
}

#[test]
fn unreferenced_materials_follow_the_emitted_image_plan() {
    let material = r#"{"pbrMetallicRoughness":{"baseColorTexture":{"index":0}}}"#;
    let primitive = r#"{"attributes":{"POSITION":0,"TEXCOORD_0":1},"material":0}"#;
    let bytes = triangle(r#"{"mesh":0}"#, primitive, material, &png(2));
    let mut prepared = prepared("panel.glb", bytes);
    // Keep the source material but remove the last reference after scene selection.
    prepared.scene.meshes[0].primitives[0].material = None;
    let meta = meta();
    let ctx = ImportContext::new(&meta, "pc");
    let settings = crate::BaoziImportSettings::default();
    let plan = crate::appearance::image_plan(&prepared.scene, "gltf", &ctx, &settings).unwrap();
    plan.images.admit("gltf").unwrap();
    let mut products = vec![];
    let encoded = crate::appearance::encode(
        &prepared.scene,
        "gltf",
        &ctx,
        &settings,
        &mut products,
        &mut vec![],
    )
    .unwrap();
    assert_eq!(encoded.texture_slots.len(), 1);
    let expected = ctx.named_subproduct("image:srgb:gltf:0").unwrap();
    assert_eq!(
        products
            .iter()
            .filter(|p| p.kind == NpakEntryKind::Image)
            .map(|p| p.reference)
            .collect::<Vec<_>>(),
        [expected]
    );
}
