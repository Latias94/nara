use super::{modular_kit::*, terrain_brush::*};
use nara_asset::AssetProductRef;
use nara_core::{EntityUuid, Quat, Vec3};
use nara_scene::spatial::Transform3d;

pub fn stroke(kind: TerrainBrushKind) -> TerrainBrushStroke {
    TerrainBrushStroke {
        kind,
        center: [8.0, 4.0],
        radius: 2.0,
        strength: 1.0,
        flatten_height: 3.0,
    }
}

pub fn instance(id: u8) -> PlacedKitInstance {
    let id: EntityUuid = format!("87ff874b-ee5c-4757-929b-fd069e1c62{id:02x}")
        .parse()
        .unwrap();
    PlacedKitInstance {
        id,
        piece_id: "hall".into(),
        transform: Transform3d::from_xyz(4.0, 0.0, -2.0).with_rotation(Quat::from_rotation_y(0.7)),
        attachment: None,
        overrides: [("nara.PointLight.intensity".into(), "8".into())].into(),
    }
}

pub fn layout() -> ModularKitLayout {
    let asset = "87ff874b-ee5c-4757-929b-fd069e1c62bf".parse().unwrap();
    let socket = |direction: f32, width| SnapSocket3d {
        position: Vec3::Z * direction,
        orientation: if direction > 0.0 {
            Quat::IDENTITY
        } else {
            Quat::from_xyzw(0.0, 1.0, 0.0, 0.0)
        },
        kind: "door".into(),
        width,
        height: 2.0,
    };
    let piece = |name: &str, width| ModularKitPiece {
        mesh: AssetProductRef::named(asset, name).unwrap(),
        collider_proxy: AssetProductRef::primary(asset),
        nav_proxy: None,
        sockets: [
            ("in".into(), socket(-1.0, width)),
            ("out".into(), socket(1.0, width)),
            ("unused".into(), socket(1.0, 0.1)),
        ]
        .into(),
    };
    ModularKitLayout::new(ModularKitAsset {
        pieces: [
            ("hall".into(), piece("hall", 2.0)),
            ("narrow".into(), piece("narrow", 0.8)),
            ("wide".into(), piece("wide", 3.0)),
        ]
        .into(),
    })
}

pub fn connected(layout: &ModularKitLayout, parent: EntityUuid, id: u8) -> PlacedKitInstance {
    let link = KitAttachment {
        parent,
        parent_socket: "out".into(),
        local_socket: "in".into(),
    };
    PlacedKitInstance {
        transform: layout.snapped_transform("hall", &link).unwrap(),
        attachment: Some(link),
        ..instance(id)
    }
}
