use nara_asset::{
    AssetProductRef, IMAGE_IMPORTER, LDTK_IMPORTER, LDTK_LEVEL_IMPORTER, TILED_IMPORTER,
    TILED_TILESET_IMPORTER, image::encode_rgba8_png,
};
use std::{fs, path::Path};

pub const SOURCE: &str = "0193a100-1111-7000-8000-000000000001";
pub const IMAGE: &str = "0193a100-1111-7000-8000-000000000002";
const EXTERNAL: &str = "0193a100-1111-7000-8000-000000000003";

pub fn scene() -> AssetProductRef {
    AssetProductRef::named(SOURCE.parse().unwrap(), "tilemap").unwrap()
}

pub fn write(root: &Path, path: &str, data: impl AsRef<[u8]>) {
    fs::write(root.join("assets").join(path), data).unwrap();
}

pub fn asset(root: &Path, name: &str, id: &str, importer: &str, data: impl AsRef<[u8]>) {
    write(root, name, data);
    let settings = match importer {
        TILED_IMPORTER | LDTK_IMPORTER => {
            r#"(mode: Strict, rules: [(match_type: "Hero", role: Spawn)])"#
        }
        _ => "()",
    };
    write(
        root,
        &format!("{name}.meta"),
        format!(r#"(id: "{id}", importer: "{importer}", settings: {settings})"#),
    );
}

pub fn png(value: u8) -> Vec<u8> {
    encode_rgba8_png(4, 2, &[value; 32]).unwrap()
}

pub fn tsx(solid: bool) -> String {
    format!(
        r#"<tileset name="ground" tilewidth="2" tileheight="2" columns="2" tilecount="2">
        <image source="tiles.png" width="4" height="2"/>
        <tile id="0"><properties><property name="solid" type="bool" value="{solid}"/></properties></tile>
    </tileset>"#
    )
}

pub fn tmx(moved: bool) -> String {
    let cells = if moved { "0,1" } else { "1,0" };
    format!(
        r#"<map orientation="orthogonal" width="2" height="1" tilewidth="2" tileheight="2">
        <tileset firstgid="1" source="ground.tsx"/>
        <layer id="1" name="Walls" width="2" height="1"><data encoding="csv">{cells}</data></layer>
        <objectgroup id="2" name="Actors"><object id="1" name="player" type="Hero" x="1" y="1"/></objectgroup>
    </map>"#
    )
}

pub fn level(moved: bool) -> String {
    let x = if moved { 2 } else { 0 };
    format!(
        r#"{{"iid":"level","layerInstances":[
        {{"__identifier":"Walls","iid":"walls","__type":"Tiles","__tilesetDefUid":3,"__gridSize":2,"gridTiles":[{{"px":[{x},0],"t":0}}]}},
        {{"__identifier":"Actors","iid":"actors","__type":"Entities","__gridSize":2,"entityInstances":[{{"__identifier":"Hero","iid":"player","px":[1,1]}}]}}
    ]}}"#
    )
}

pub fn map_project(ldtk: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("assets")).unwrap();
    asset(root, "tiles.png", IMAGE, IMAGE_IMPORTER, png(12));
    if ldtk {
        asset(
            root,
            "world.ldtk",
            SOURCE,
            LDTK_IMPORTER,
            r#"{
            "defs":{"tilesets":[{"identifier":"World","uid":3,"tileGridSize":2,"pxWid":4,"pxHei":2,"relPath":"tiles.png","enumTags":[{"enumValueId":"Solid","tileIds":[0]}]}]},
            "levels":[{"identifier":"Level","iid":"level","pxWid":4,"pxHei":2,"layerInstances":null,"externalRelPath":"level.ldtkl"}]
        }"#,
        );
        asset(
            root,
            "level.ldtkl",
            EXTERNAL,
            LDTK_LEVEL_IMPORTER,
            level(false),
        );
    } else {
        asset(root, "stage.tmx", SOURCE, TILED_IMPORTER, tmx(false));
        asset(
            root,
            "ground.tsx",
            EXTERNAL,
            TILED_TILESET_IMPORTER,
            tsx(true),
        );
    }
    dir
}
