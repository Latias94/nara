use super::*;

#[test]
fn orientation_plane_uses_flips_before_quarter_turns() {
    for bits in 0..16 {
        let transform = TileTransform::from_nibble(bits).unwrap();
        assert_eq!(transform.nibble(), bits);
        assert_eq!(transform.flip_h, bits & 1 != 0);
        assert_eq!(transform.flip_v, bits & 2 != 0);
        assert_eq!(transform.rotation as u8, bits >> 2);
    }
    assert_eq!(TileTransform::from_nibble(16), None);
}

#[cfg(feature = "authoring")]
#[test]
fn ntls_v2_roundtrips_logical_terrain_and_oriented_layers() {
    let source = r#"TileSet(
        image:"0193a100-1111-7000-8000-000000000001",
        layout:(tile_size:(1.,1.),columns:2,rows:1),tiles:[(),()],
        terrains:[(name:"ground",default_tile:(0),group_mask:(2147483648),collision:(solid:true,collision_group:3)),(name:"sky",default_tile:(1))],
        auto_layers:[(id:0,name:"base"),(id:7,name:"border",topology:DualGrid,z_order_offset:-2)],
        rules:[
            (terrain:(0),priority:1,neighbors:(n:Group((2147483648)),e:NotGroup((1)),w:NotEmpty),candidates:[(tile:(1),weight:1,transform:(flip_h:true,rotation:Ccw90))]),
            (terrain:(0),priority:0,neighbors:(),candidates:[(tile:(0),weight:1)],layer:7,chance:5025,symmetry:All8,extra_neighbors:[((-3,3),NotEmpty)],dual_corners:Some((Empty,SameTerrain,DifferentTerrain,Terrain((1)))))
        ]
    )"#;
    let mut asset = TileSetAsset::from_ron(source).unwrap();
    assert_eq!(asset.terrains[1].collision, TileDefinition::default());
    assert_eq!(asset.terrains[1].group_mask, TerrainGroupMask(0));
    assert_eq!(asset.rules[0].chance, 10_000);
    assert_eq!(
        asset.rules[1].candidates[0].transform,
        TileTransform::IDENTITY
    );
    let bytes = asset.encode_cooked().unwrap();
    assert_eq!(&bytes[..6], b"NTLS\x02\0");
    let decoded = TileSetAsset::from_cooked(&bytes).unwrap();
    assert_eq!(decoded, asset);
    assert_eq!(decoded.encode_cooked().unwrap(), bytes);
    let terrain = TileTerrainId(0);
    let mut neighbors = [None; 8];
    neighbors[0] = Some(terrain);
    neighbors[6] = Some(terrain);
    let expected = Some(ResolvedRuleTile {
        tile: TileIndex(1),
        transform: TileTransform::from_turns(true, false, 1),
    });
    assert_eq!(decoded.resolve_rule_tile(terrain, neighbors, 0), expected);
    assert_eq!(
        decoded
            .rule_lookup()
            .unwrap()
            .resolve_rule_tile(terrain, neighbors, 0),
        expected
    );
    let mut bad = bytes.clone();
    bad[4] = 1;
    assert!(matches!(
        TileSetAsset::from_cooked(&bad),
        Err(TileSetAssetError::UnsupportedVersion(1))
    ));
    let mut bad = bytes;
    *bad.last_mut().unwrap() = 16;
    assert!(TileSetAsset::from_cooked(&bad).is_err());
    assert!(TileSetAsset::from_ron(&source.replace("-3,3", "-4,3")).is_err());
    assert!(TileSetAsset::from_ron(&source.replace("5025", "10001")).is_err());
    asset.rules[1]
        .extra_neighbors
        .resize(17, ([1, 1], TileNeighborMatch::Any));
    assert!(asset.encode_cooked().is_err());
}
