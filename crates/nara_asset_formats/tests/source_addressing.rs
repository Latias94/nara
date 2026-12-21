#![cfg(feature = "authoring")]

use nara_asset_core::AssetSourcePath;

fn source(path: &str) -> AssetSourcePath {
    AssetSourcePath::new(path).unwrap()
}

#[test]
fn canonical_source_path_wire_is_a_validated_string_in_json_and_ron() {
    let path = source("Content/Images/player.png");
    for wire in [
        serde_json::to_string(&path).unwrap(),
        ron::to_string(&path).unwrap(),
    ] {
        assert_eq!(wire, r#""Content/Images/player.png""#);
        assert_eq!(
            serde_json::from_str::<AssetSourcePath>(&wire).unwrap(),
            path
        );
        assert_eq!(ron::from_str::<AssetSourcePath>(&wire).unwrap(), path);
    }
    for invalid in [
        "",
        "/absolute.png",
        "textures\\player.png",
        "C:/player.png",
        "textures/./player.png",
        "textures/../player.png",
        "textures//player.png",
        "textures/player.png/",
        "textures/player\0.png",
    ] {
        let json = serde_json::to_string(invalid).unwrap();
        let ron = ron::to_string(invalid).unwrap();
        assert!(serde_json::from_str::<AssetSourcePath>(&json).is_err());
        assert!(ron::from_str::<AssetSourcePath>(&ron).is_err());
    }
    for invalid_shape in ["null", "7", "[]", r#"{"path":"Content/Images/player.png"}"#] {
        assert!(serde_json::from_str::<AssetSourcePath>(invalid_shape).is_err());
    }
}
