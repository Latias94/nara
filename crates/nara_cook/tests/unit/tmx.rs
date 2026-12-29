use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use flate2::{
    Compression,
    read::{GzEncoder, ZlibEncoder},
};
use nara_asset::tilemap::TileNeighborMatch as Match;
use std::io::Read;

fn tmx(data: &str) -> String {
    format!(
        r#"<map orientation="orthogonal" width="2" height="1" tilewidth="8" tileheight="8"><tileset firstgid="1" name="base" tilewidth="8" tileheight="8" columns="2" tilecount="2"><image source="grid.png"/></tileset><layer id="1" name="land">{data}</layer></map>"#
    )
}
fn read(s: &str) -> Result<ImportedTiledMap, Import2dError> {
    import_tiled_tmx(s.as_bytes(), &mut |_| panic!("unexpected external"))
}
fn encoded(payload: &[u8], codec: &str) -> String {
    let mut bytes = vec![];
    match codec {
        "zlib" => {
            ZlibEncoder::new(payload, Compression::default())
                .read_to_end(&mut bytes)
                .unwrap();
        }
        "gzip" => {
            GzEncoder::new(payload, Compression::default())
                .read_to_end(&mut bytes)
                .unwrap();
        }
        "zstd" => {
            bytes = ruzstd::encoding::compress_to_vec(
                payload,
                ruzstd::encoding::CompressionLevel::Fastest,
            )
        }
        _ => bytes.extend(payload),
    }
    let attr = if codec.is_empty() {
        String::new()
    } else {
        format!(r#"compression="{codec}""#)
    };
    format!(
        r#"<data encoding="base64" {attr}> {} </data>"#,
        STANDARD.encode(bytes)
    )
}
#[test]
fn xml_csv_raw_and_compressed_tiles_are_exact_and_share_flip_decoding() {
    let mut cases = vec![
        r#"<data encoding="csv">4026531842,<![CDATA[0]]></data>"#.to_owned(),
        r#"<data><tile gid="4026531842"/><tile gid="0"/></data>"#.to_owned(),
    ];
    for codec in ["", "zlib", "gzip", "zstd"] {
        cases.push(encoded(&[2, 0, 0, 240, 0, 0, 0, 0], codec));
        for invalid in [&[0; 7][..], &[0; 9], &[0; 8192]] {
            assert!(read(&tmx(&encoded(invalid, codec))).is_err());
        }
    }
    for data in cases {
        let map = read(&tmx(&data)).unwrap();
        let TiledLayer::TileLayer { tiles, .. } = &map.layers[0] else {
            panic!()
        };
        assert_eq!(tiles, &[TiledTile::from(0xf0000002), TiledTile::from(0)]);
    }
}
const TSX: &str = r##"<tileset name="A &amp; B" tilewidth="8" tileheight="8" tilecount="2" columns="2">
<image source="../art/tiles.png" width="16" height="8"/>
<properties><property name="normal_map" type="file" value="normal.png"/></properties>
<tile id="1" probability="3"/><wangsets><wangset name="terrain" type="edge" tile="-1"><wangcolor name="water" color="#0000ff" tile="-1" probability="1"/>
<wangtile tileid="0" wangid="1,0,0,0,1,0,0,0"/><wangtile tileid="1" wangid="1,0,0,0,1,0,0,0"/></wangset></wangsets></tileset>"##;
const EXTERNAL: &str = r#"<map orientation="orthogonal" width="0" height="0" infinite="1" tilewidth="8" tileheight="8">
<tileset firstgid="1" source="subdir/tiles.tsx"/>
<layer name="floor" width="100017" height="1"><data encoding="csv"><chunk x="-16" y="0" width="1" height="1">1</chunk><chunk x="100000" y="0" width="1" height="1">2</chunk></data></layer>
<objectgroup name="objects"><object id="1" x="2" y="3"><polygon points="0,0 1,2 -3,4"/></object><object id="2" x="0" y="0"><polyline points="4,1 0,0"/></object></objectgroup>
<properties><property name="title">abc<![CDATA[<a>]]>&amp;&#65;&#x42;</property></properties></map>"#;
fn check_sparse(map: &ImportedTiledMap) {
    assert!(map.infinite);
    let TiledLayer::TileLayer { chunks, tiles, .. } = &map.layers[0] else {
        panic!()
    };
    assert!(tiles.is_empty());
    assert_eq!(chunks.len(), 2);
    assert_eq!((chunks[0].x, chunks[1].x), (-16, 100000));
    assert_eq!(chunks[1].tiles[0].gid, 2);
    let TiledLayer::ObjectGroup { objects, .. } = &map.layers[1] else {
        panic!()
    };
    assert_eq!(objects[0].polygon.as_ref().unwrap()[2], [-3., 4.]);
    assert_eq!(objects[1].polyline.as_ref().unwrap()[0], [4., 1.]);
}
#[test]
fn tsx_paths_sparse_objects_and_wang_edges() {
    let map = import_tiled_tmx(EXTERNAL.as_bytes(), &mut |path| {
        assert_eq!(path, "subdir/tiles.tsx");
        Ok(TSX.as_bytes().to_owned())
    })
    .unwrap();
    check_sparse(&map);
    let set = &map.tilesets[0];
    assert_eq!(set.name, "A & B");
    assert_eq!(set.image.as_deref(), Some("art/tiles.png"));
    assert_eq!(
        set.companion_map_paths().unwrap().normal_map.as_deref(),
        Some("subdir/normal.png")
    );
    assert_eq!(
        map.properties["title"],
        TiledPropertyValue::String("abc<a>&AB".into())
    );
    let rules = lower_wang_set_to_nara_rules(&set.wang_sets[0]).unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].candidates.len(), 2);
    assert_eq!(rules[0].candidates[1].weight, 3);
    assert_eq!(rules[0].neighbors.n, Match::SameTerrain);
    assert_eq!(rules[0].neighbors.w, Match::DifferentTerrain);
    assert_eq!(rules[0].neighbors.se, Match::Any);
}
#[test]
fn json_chunks_polygons_multi_tileset_and_dual_corners() {
    let mut doc = tiled();
    doc["infinite"] = json!(true);
    doc["layers"][0] = json!({"name":"floor","type":"tilelayer","chunks":[{"x":-16,"y":0,"width":1,"height":1,"data":[1]},{"x":100000,"y":0,"width":1,"height":1,"data":[2]}]});
    doc["layers"][1]["objects"] = json!([{"id":1,"x":2,"y":3,"polygon":[{"x":0,"y":0},{"x":1,"y":2},{"x":-3,"y":4}]},{"id":2,"x":0,"y":0,"polyline":[{"x":4,"y":1},{"x":0,"y":0}]}]);
    doc["tilesets"].as_array_mut().unwrap().push(json!({"name":"second","firstgid":5,"tilewidth":8,"tileheight":8,"tilecount":1,"columns":1,"wangsets":[{"name":"corners","type":"corner","wangtiles":[{"tileid":0,"wangid":[0,1,0,0,0,1,0,0]}]}]}));
    let mut map = import_tiled_json(&serde_json::to_vec(&doc).unwrap()).unwrap();
    check_sparse(&map);
    assert_eq!(map.tileset_for_gid(5).unwrap().1, 0);
    assert!(map.tileset_for_gid(4).is_none());
    let set = &mut map.tilesets[1].wang_sets[0];
    let rule = &lower_wang_set_to_nara_rules(set).unwrap()[0];
    assert_eq!(
        rule.dual_corners,
        Some([
            Match::SameTerrain,
            Match::DifferentTerrain,
            Match::DifferentTerrain,
            Match::SameTerrain
        ])
    );
    set.wang_tiles[0].wang_id[3] = 2;
    assert!(lower_wang_set_to_nara_rules(set).is_err());
    doc["layers"][0]["chunks"][0]["width"] = json!(u32::MAX);
    assert!(import_tiled_json(&serde_json::to_vec(&doc).unwrap()).is_err());
}
#[test]
fn xml_rejects_entities_invalid_structure_cycles_and_excess_work() {
    let map = tmx(r#"<data encoding="csv">1,2</data>"#);
    for bad in [
        format!("<!DOCTYPE map>{map}"),
        format!(r#"<!DOCTYPE map [<!ENTITY x "bad">]>{map}"#),
        map.replace("land", "&undefined;"),
        map.replace("1,2", "1,&undefined;"),
        map.replace("1,2", "1,&#0;"),
        map.replace("1,2", "1,2,3"),
        map.replace("</layer>", "</group>"),
        format!("{map}{map}"),
        map.replace("</map>", &"<group>".repeat(40)),
    ] {
        assert!(read(&bad).is_err(), "{bad}");
    }
    for n in 0..map.len() {
        assert!(read(&map[..n]).is_err());
    }
    let duplicate = EXTERNAL.replace(
        "<layer ",
        r#"<tileset source="subdir/./tiles.tsx" firstgid="3"/><layer "#,
    );
    let mut count = 0;
    assert!(
        import_tiled_tmx(duplicate.as_bytes(), &mut |_| {
            count += 1;
            Ok(TSX.as_bytes().to_vec())
        })
        .is_err()
    );
    assert_eq!(count, 1);
    assert!(
        import_tiled_tmx(EXTERNAL.as_bytes(), &mut |_| Ok(
            br#"<tileset source="tiles.tsx"/>"#.to_vec()
        ))
        .is_err()
    );
    let data = encoded(&vec![0; MAX_CELLS * 4], "zlib");
    let layers = format!(r#"<layer width="512" height="512">{data}</layer>"#).repeat(3);
    assert!(read(&format!(r#"<map orientation="orthogonal" width="512" height="512" tilewidth="8" tileheight="8">{layers}</map>"#)).is_err());
}
