use nara_asset::model::{
    named_animation_product, named_material_product, named_mesh_product, named_node_id,
    named_skeleton_product, named_skinned_mesh_product,
};
use nara_cook::schema::SCHEMA_CACHE_PATH;
use nara_reflect::{
    AssetReferenceDemand, ComponentCapability, ComponentFieldId, ComponentFieldPath,
    ComponentFieldSchema, ComponentSchema, ComponentSchemaCatalog, ComponentSchemaVersion,
    ComponentTypeId, ComponentValueShape,
};
use serde_json::{Value, json};

use super::*;

const SCENE_ID: &str = "a3f0ba10-0100-7000-8000-000000000201";

#[test]
fn blender_reimport_keeps_authored_product_links_and_reports_missing_materials() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture::write_project(root).unwrap();
    let assets = root.join(fixture::ASSET_ROOT);
    let panel_path = assets.join("panel.glb");
    let bytes = fs::read(&panel_path).unwrap();
    let json_end = 20 + u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    let mut original: Value = serde_json::from_slice(&bytes[20..json_end]).unwrap();
    let bin_chunk = &bytes[json_end..];
    for (image, name) in original["images"].as_array_mut().unwrap().iter_mut().zip([
        "albedo.png",
        "normal.png",
        "metallic-roughness.png",
    ]) {
        image["name"] = json!(name);
    }
    let nodes = original["nodes"].as_array_mut().unwrap();
    let display = nodes.len();
    nodes.push(json!({"name": "Display", "mesh": 0}));
    original["scenes"][0]["nodes"]
        .as_array_mut()
        .unwrap()
        .push(json!(display));
    write_glb(&panel_path, &original, bin_chunk);

    let source = primary(fixture::GLB_ID).source_id();
    let paint = named_material_product(source, "Paint").unwrap();
    let mesh = named_mesh_product(source, "Panel", 0).unwrap();
    let skinned_mesh = named_skinned_mesh_product(source, "Panel", 0).unwrap();
    let rig = named_skeleton_product(source, "Panel rig").unwrap();
    let lift = named_animation_product(source, "Lift").unwrap();
    let references = [paint, mesh, skinned_mesh, rig, lift];
    write_scene(root, &assets, references);

    let first = cook(root);
    assert_eq!((first.cache_hits, first.cache_misses), (0, 2));
    verify_archive(&first.archive, references);

    let mut reexport = original;
    prepend_decoys(&mut reexport);
    write_glb(&panel_path, &reexport, bin_chunk);
    let after = cook(root);
    assert_eq!((after.cache_hits, after.cache_misses), (1, 1));
    // Decoy mesh, skin, NPAN property clip, PCLIP skeletal clip, material, and image.
    assert_eq!(after.assets, first.assets + 6);
    verify_archive(&after.archive, references);

    let good_archive = fs::read(&after.archive).unwrap();
    for (index, name) in [(1, "PaintV2"), (0, "Paint")] {
        let mut edit = reexport.clone();
        edit["materials"][index]["name"] = json!(name);
        write_glb(&panel_path, &edit, bin_chunk);
        let error = cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
        assert!(
            matches!(error, DeliveryError::MissingProduct {
                reference,
                source_path: Some(ref source_path),
                owner: Some(owner),
                owner_path: Some(ref owner_path),
            } if reference == paint && source_path == "assets/panel.glb"
                && owner == primary(SCENE_ID) && owner_path == "assets/reimport.scene.ron"),
            "{error}"
        );
        let message = error.to_string();
        assert!(message.contains(&paint.to_string()));
        assert!(message.contains("from 'assets/panel.glb'"));
        assert!(message.contains("referenced by 'assets/reimport.scene.ron'"));
        assert_eq!(fs::read(&after.archive).unwrap(), good_archive);
    }
}

fn write_scene(
    root: &Path,
    assets: &Path,
    [paint, mesh, skinned_mesh, rig, lift]: [AssetProductRef; 5],
) {
    let playback = ComponentSchema::new(
        ComponentTypeId::new("fixture.Playback"),
        "Playback",
        ComponentSchemaVersion::ONE,
    )
    .with_capabilities(ComponentCapability::SCENE_AUTHORING)
    .with_postcard_codec()
    .with_fields(["skin", "clip", "mesh"].map(|field| {
        ComponentFieldSchema::required(
            ComponentFieldId::new(field),
            field,
            ComponentFieldPath::from_fields([field]),
            ComponentValueShape::asset_ref(AssetReferenceDemand::Immediate),
        )
        .with_capabilities([ComponentCapability::Scene, ComponentCapability::AssetRef])
    }));
    let catalog = ComponentSchemaCatalog::from_components([playback]).unwrap();
    let schema_path = root.join(SCHEMA_CACHE_PATH);
    fs::create_dir_all(schema_path.parent().unwrap()).unwrap();
    fs::write(schema_path, catalog.to_json_string().unwrap()).unwrap();
    fs::write(
        root.join("nara.toml"),
        format!("[project]\nname = 'Baozi reimport'\nversion = '0.1.0'\n[delivery]\nscenes = ['{SCENE_ID}']\n"),
    )
    .unwrap();
    fs::write(
        assets.join("reimport.scene.ron.meta"),
        format!(r#"AssetMeta(id:"{SCENE_ID}",importer:"nara.scene",settings:())"#),
    )
    .unwrap();
    fs::write(
        assets.join("reimport.scene.ron"),
        format!(
            r#"Scene(version:1,id:"{SCENE_ID}",entities:[(
                id:"a3f0ba10-0100-7000-8000-000000000202",
                name:"Panel",
                components:{{
                    "nara.Mesh3d": "product:{mesh}",
                    "nara.StandardMaterial": "product:{paint}",
                    "fixture.Playback":(skin:"product:{rig}",clip:"product:{lift}",mesh:"product:{skinned_mesh}"),
                }},
            )])"#,
        ),
    )
    .unwrap();
}

fn verify_archive(archive: &Path, [paint, mesh, skinned_mesh, rig, lift]: [AssetProductRef; 5]) {
    let source = RuntimeAssetSource::from_npak(archive).unwrap();
    let scene = load(&source, primary(SCENE_ID), SceneAssetLoader::default());
    let mut expected = [paint, mesh, skinned_mesh, rig, lift];
    expected.sort_unstable();
    assert_eq!(scene.value().asset_dependencies(), expected);
    let material = load(&source, paint, Material3dAssetLoader);
    let descriptor = material.value().descriptor();
    assert_eq!((descriptor.metallic, descriptor.roughness), (0.5, 0.75));
    let albedo_ref =
        AssetProductRef::named(paint.source_id(), "image:srgb:name:albedo.png").unwrap();
    let base_image_ref = descriptor
        .base_color_texture
        .as_ref()
        .unwrap()
        .texture
        .product_ref()
        .unwrap();
    assert_eq!(base_image_ref, albedo_ref);
    let image = load(&source, base_image_ref, ImageAssetLoader);
    assert_pixel(image.value(), ImageColorSpace::Srgb, ALBEDO);
    let rigid = load(&source, mesh, MeshAssetLoader);
    assert!(rigid.value().attributes().skin.is_none());
    let skinned = load(&source, skinned_mesh, MeshAssetLoader);
    let skeleton = load(&source, rig, SkeletonAssetLoader);
    skinned.value().validate_skin(skeleton.value()).unwrap();
    let clip = load(&source, lift, PropertyAnimationLoader);
    let tip = named_node_id(paint.source_id(), &["Root", "Tip"]).unwrap();
    assert_eq!(clip.value().tracks().len(), 3);
    assert!(
        clip.value()
            .tracks()
            .iter()
            .all(|track| track.target_child == Some(tip))
    );
}

fn prepend_decoys(document: &mut Value) {
    let nodes = document["nodes"].as_array_mut().unwrap();
    for node in &mut *nodes {
        for field in ["mesh", "skin"] {
            if let Some(index) = node.get_mut(field) {
                shift(index, 1);
            }
        }
        if let Some(children) = node.get_mut("children") {
            for child in children.as_array_mut().unwrap() {
                shift(child, 2);
            }
        }
    }
    nodes.insert(0, json!({"name": "DecoyRoot", "children": [1]}));
    nodes.insert(1, json!({"name": "DecoyChild", "mesh": 0, "skin": 0}));
    let roots = document["scenes"][0]["nodes"].as_array_mut().unwrap();
    for root in &mut *roots {
        shift(root, 2);
    }
    roots.insert(0, json!(0));

    let mut mesh = document["meshes"][0].clone();
    mesh["name"] = json!("DecoyMesh");
    document["meshes"][0]["primitives"][0]["material"] = json!(1);
    document["meshes"].as_array_mut().unwrap().insert(0, mesh);
    let mut skin = document["skins"][0].clone();
    skin["name"] = json!("DecoySkin");
    skin["skeleton"] = json!(0);
    skin["joints"] = json!([1, 0]);
    shift(&mut document["skins"][0]["skeleton"], 2);
    for joint in document["skins"][0]["joints"].as_array_mut().unwrap() {
        shift(joint, 2);
    }
    document["skins"].as_array_mut().unwrap().insert(0, skin);

    let mut clip = document["animations"][0].clone();
    clip["name"] = json!("DecoyClip");
    for channel in clip["channels"].as_array_mut().unwrap() {
        channel["target"]["node"] = json!(1);
    }
    for animation in document["animations"].as_array_mut().unwrap() {
        for channel in animation["channels"].as_array_mut().unwrap() {
            shift(&mut channel["target"]["node"], 2);
        }
    }
    document["animations"]
        .as_array_mut()
        .unwrap()
        .insert(0, clip);

    let material = &mut document["materials"][0];
    shift(&mut material["normalTexture"]["index"], 1);
    for slot in ["baseColorTexture", "metallicRoughnessTexture"] {
        shift(&mut material["pbrMetallicRoughness"][slot]["index"], 1);
    }
    document["materials"].as_array_mut().unwrap().insert(0, json!({
        "name": "DecoyMat",
        "pbrMetallicRoughness": {"baseColorFactor": [0, 1, 0, 1], "baseColorTexture": {"index": 0}},
    }));
    let mut image = document["images"][0].clone();
    image["name"] = json!("decoy.png");
    document["images"].as_array_mut().unwrap().insert(0, image);
    let textures = document["textures"].as_array_mut().unwrap();
    for texture in &mut *textures {
        shift(&mut texture["source"], 1);
    }
    textures.insert(0, json!({"source": 0}));
}

fn shift(index: &mut Value, amount: u64) {
    *index = json!(index.as_u64().unwrap() + amount);
}

fn write_glb(path: &Path, document: &Value, bin_chunk: &[u8]) {
    let mut json = serde_json::to_vec(document).unwrap();
    json.resize(json.len().next_multiple_of(4), b' ');
    let mut glb = b"glTF".to_vec();
    glb.extend(2_u32.to_le_bytes());
    glb.extend(((20 + json.len() + bin_chunk.len()) as u32).to_le_bytes());
    glb.extend((json.len() as u32).to_le_bytes());
    glb.extend(b"JSON");
    glb.extend(json);
    glb.extend(bin_chunk);
    fs::write(path, glb).unwrap();
}
