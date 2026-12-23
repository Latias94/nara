use std::{
    process::ExitStatus,
    time::{Duration, UNIX_EPOCH},
};

use nara_asset::cooked::{NpakArchive, NpakCompression, NpakEntryKind};
use nara_audio::AudioClipSource;
use nara_reflect::{
    ComponentCapability, ComponentSchema, ComponentSchemaVersion, ComponentTypeId, ComponentValue,
    Schema,
};
use nara_scene::{
    authoring::{SceneComponent, SceneDocument},
    cooked::CookedScene,
};

use crate::schema::{SCHEMA_CACHE_PATH, finish_refresh};

use super::*;

#[cfg(unix)]
use std::os::unix::process::ExitStatusExt as _;
#[cfg(windows)]
use std::os::windows::process::ExitStatusExt as _;

const ENTRY: &str = "0193a100-1111-7000-8000-000000000001";
const PREFAB: &str = "0193a100-1111-7000-8000-000000000002";
const PNG: &str = "0193a100-1111-7000-8000-000000000003";
const MATERIAL: &str = "0193a100-1111-7000-8000-000000000004";
const SHADER: &str = "0193a100-1111-7000-8000-000000000005";
const UNUSED: &str = "0193a100-1111-7000-8000-000000000006";

const VALID_SHADER: &str = "fn material_fragment(sampled: vec4<f32>, tint: vec4<f32>, uv: vec2<f32>) -> vec4<f32> { return sampled * tint * material_parameters.color; }";

mod fret;
mod image_links;
mod nav;
mod roots;
#[cfg(feature = "web-export")]
mod targets;
mod wesl;

mod admission;
mod animation;
mod builtin_links;
mod cooked_content;
mod custom_importers;
mod export;
mod prefabs;

fn fixture(project: &Path) {
    fs::write(project.join("nara.toml"), format!("[project]\nname = \"Fixture\"\nversion = \"0.1.0\"\n[delivery]\nscenes = [\"{ENTRY}\"]\n")).unwrap();
    let root = project.join("assets");
    fs::create_dir(&root).unwrap();
    let put = |name: &str, id: &str, importer: &str, bytes: &[u8]| {
        fs::write(root.join(name), bytes).unwrap();
        fs::write(
            root.join(format!("{name}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    };
    put(
        "entry.scene.ron",
        ENTRY,
        "nara.scene",
        format!(
            r#"
Scene(version: 1, id: "0513a100-1111-7000-8000-000000000001",
    assets: {{"node": (id: "{PREFAB}", hint: "node.prefab.ron")}},
    entities: [(id: "0513a100-1111-7000-8000-000000000002", name: "Node", prefab: "@node")])"#
        )
        .as_bytes(),
    );
    put("node.prefab.ron", PREFAB, "nara.prefab", format!(r#"
Prefab(version: 1, id: "0513a100-1111-7000-8000-000000000003",
    assets: {{"pixel": (id: "{PNG}", hint: "pixel.png"), "paint": (id: "{MATERIAL}", hint: "effect.mat2d.ron")}},
    entities: [(id: "0513a100-1111-7000-8000-000000000004", name: "Sprite",
        components: {{"nara.SpriteSource": (size: (12.0, 8.0), image: "@pixel", material: "@paint")}})])"#).as_bytes());
    put(
        "pixel.png",
        PNG,
        "nara.image",
        include_bytes!("../../fixtures/power-cell.png"),
    );
    put(
        "effect.mat2d.ron",
        MATERIAL,
        "nara.material-2d",
        format!(
            r#"Material2d(shader: "{SHADER}", parameters: {{"color": Vec4((1.0,1.0,1.0,1.0))}})"#
        )
        .as_bytes(),
    );
    put(
        "effect.2d.wgsl",
        SHADER,
        "nara.shader-2d",
        VALID_SHADER.as_bytes(),
    );
    put("unused.txt", UNUSED, "nara.raw", b"unused");
}
