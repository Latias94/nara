use std::collections::BTreeSet;

use nara_asset::AssetProductRef;
use nara_core::{AssetId, EntityUuid};
use nara_reflect::{ComponentSchemaVersion, ComponentTypeId, ComponentValue, Schema as _};
use nara_render_data::{BloomSettings, RenderQualityTier};
use nara_render_data_3d::{DdgiVolume3d, GpuParticleEmitter3d};
use nara_scene::{
    authoring::{SceneComponent, SceneDocument, SceneEntity, SpriteSource},
    components::{
        CameraSource, Collider3dSource, DirectionalLight, ParticleEmitter3dSource, PointLight,
    },
    spatial::{Transform, Visibility},
};

use super::{
    Preview3dCameraStatus, Preview3dLiveObservations, Preview3dMissingProduct,
    Preview3dParityReport, Preview3dProxyEntry, Preview3dSupportLevel, Preview3dViewMode,
    preview_3d_capabilities, preview_3d_capability,
};

fn entity_id(suffix: u16) -> EntityUuid {
    format!("90b87da8-b82a-4a5f-90d0-ab6ea378{suffix:04x}")
        .parse()
        .unwrap()
}

fn asset_id(suffix: u16) -> AssetId {
    format!("0193a200-1111-7000-8000-00000000{suffix:04x}")
        .parse()
        .unwrap()
}

#[test]
fn manifest_entries_are_unique_with_reasons() {
    let mut seen = BTreeSet::new();
    for entry in preview_3d_capabilities() {
        assert!(
            seen.insert(entry.component_id),
            "duplicate 3D capability entry for {}",
            entry.component_id
        );
        assert!(
            !entry.reason.trim().is_empty(),
            "empty 3D capability reason for {}",
            entry.component_id
        );
    }
    assert_eq!(
        preview_3d_capability(CameraSource::COMPONENT_ID).map(|c| c.support),
        Some(Preview3dSupportLevel::Supported)
    );
    assert_eq!(
        preview_3d_capability(Collider3dSource::COMPONENT_ID).map(|c| c.support),
        Some(Preview3dSupportLevel::ProxyOrOverlay)
    );
    for play_only in [
        ParticleEmitter3dSource::COMPONENT_ID,
        GpuParticleEmitter3d::COMPONENT_ID,
        DdgiVolume3d::COMPONENT_ID,
        BloomSettings::COMPONENT_ID,
    ] {
        assert_eq!(
            preview_3d_capability(play_only).map(|c| c.support),
            Some(Preview3dSupportLevel::PlayOnly)
        );
    }
}

#[test]
fn unlit_room_has_studio_fill_only_in_studio_mode_and_never_in_game_camera() {
    let mut doc = SceneDocument::new("4a66a71f-f13a-4d5b-8c0c-b561f7838399".parse().unwrap());
    let mut room = SceneEntity::new(entity_id(1), "Unlit Room");
    room.set(&Transform::IDENTITY).unwrap();
    room.set(&Collider3dSource::default()).unwrap();
    doc.entities = vec![room];

    let studio = Preview3dParityReport::inspect_document(
        &doc,
        Preview3dViewMode::Studio,
        RenderQualityTier::High,
    );
    assert!(studio.studio_fill_active);
    assert_eq!(studio.authored_light_count, 0);
    assert_eq!(studio.proxies.len(), 1);
    assert!(!studio.camera.has_camera());

    let game_cam = Preview3dParityReport::inspect_document(
        &doc,
        Preview3dViewMode::GameCamera,
        RenderQualityTier::Medium,
    );
    assert!(!game_cam.studio_fill_active);
    assert_eq!(game_cam.quality_tier, RenderQualityTier::Medium);
    assert!(game_cam.has_discrepancies());
    assert!(game_cam.summary().contains("Lights: 0 (unlit)"));
    assert!(game_cam.summary().contains("No authored camera"));

    // Even if live observations mistakenly claim studio fill is active, GameCamera clamps it false.
    let clamped = Preview3dParityReport::from_document_and_live(
        Some(&doc),
        Preview3dViewMode::GameCamera,
        RenderQualityTier::Low,
        Preview3dLiveObservations {
            studio_fill_active: true,
            proxies: vec![Preview3dProxyEntry {
                entity: entity_id(1),
                name: "Unlit Room".to_owned(),
                reason: "proxy".to_owned(),
            }],
            missing_products: vec![Preview3dMissingProduct {
                entity: entity_id(1),
                product: AssetProductRef::primary(asset_id(1)),
                kind: "model".to_owned(),
                reason: "missing".to_owned(),
            }],
            ..Default::default()
        },
    );
    assert!(!clamped.studio_fill_active);
    assert_eq!(clamped.missing_products.len(), 1);
}

#[test]
fn report_selects_lowest_order_visible_camera_and_classifies_skipped_components() {
    let mut doc = SceneDocument::new("4a66a71f-f13a-4d5b-8c0c-b561f783839a".parse().unwrap());

    let mut hidden_cam = SceneEntity::new(entity_id(1), "Hidden Cam");
    hidden_cam.set(&Transform::IDENTITY).unwrap();
    hidden_cam.set(&Visibility::Hidden).unwrap();
    hidden_cam
        .set(&CameraSource {
            order: -10,
            ..CameraSource::pbr_3d()
        })
        .unwrap();

    let mut primary_cam = SceneEntity::new(entity_id(2), "Main Cam");
    primary_cam.set(&Transform::IDENTITY).unwrap();
    primary_cam
        .set(&CameraSource {
            order: 1,
            ..CameraSource::pbr_3d()
        })
        .unwrap();
    primary_cam.set(&BloomSettings::default()).unwrap();

    let mut secondary_cam = SceneEntity::new(entity_id(3), "Secondary Cam");
    secondary_cam.set(&Transform::IDENTITY).unwrap();
    secondary_cam
        .set(&CameraSource {
            order: 5,
            ..CameraSource::pbr_3d()
        })
        .unwrap();

    let mut fx = SceneEntity::new(entity_id(4), "Effects");
    fx.set(&Transform::IDENTITY).unwrap();
    fx.set(&DirectionalLight::default()).unwrap();
    fx.set(&PointLight::default()).unwrap();
    fx.set(&ParticleEmitter3dSource::default()).unwrap();
    fx.set(&DdgiVolume3d::default()).unwrap();
    fx.set(&SpriteSource::default()).unwrap();
    fx.components.insert(
        ComponentTypeId::new("game.VaultDoorController"),
        SceneComponent::known(ComponentSchemaVersion::ONE, ComponentValue::Bool(true)),
    );

    doc.entities = vec![hidden_cam, primary_cam, secondary_cam, fx];

    let report = Preview3dParityReport::inspect_document(
        &doc,
        Preview3dViewMode::GameCamera,
        RenderQualityTier::Ultra,
    );
    assert_eq!(
        report.camera,
        Preview3dCameraStatus::AuthoredEntity {
            entity: entity_id(2),
            name: "Main Cam".to_owned(),
            order: 1,
        }
    );
    assert_eq!(report.authored_camera_count, 3);
    assert_eq!(report.authored_light_count, 1);
    assert!(!report.studio_fill_active);

    let skipped_ids: Vec<&str> = report
        .skipped_components
        .iter()
        .map(|entry| entry.component_id.as_str())
        .collect();
    assert_eq!(
        skipped_ids,
        vec![
            "game.VaultDoorController",
            BloomSettings::COMPONENT_ID,
            DdgiVolume3d::COMPONENT_ID,
            ParticleEmitter3dSource::COMPONENT_ID,
        ]
    );
    assert!(!skipped_ids.contains(&SpriteSource::COMPONENT_ID));
}

#[test]
fn deep_hierarchy_visibility_memoization_preserves_inheritance_overrides_and_cycles() {
    let mut entities = Vec::with_capacity(2002);
    for depth in 0u16..2000 {
        let mut entity = SceneEntity::new(entity_id(depth + 1), format!("Node{depth}"));
        if depth > 0 {
            entity.parent = Some(entity_id(depth));
        }
        if depth == 0 {
            entity.set(&Visibility::Hidden).unwrap();
        } else if depth == 1000 {
            entity.set(&Visibility::Visible).unwrap();
        } else if depth % 2 == 1 {
            entity.set(&Visibility::Inherited).unwrap();
        }
        if depth == 999 || depth == 1999 {
            entity.set(&Transform::IDENTITY).unwrap();
            entity.set(&PointLight::default()).unwrap();
            entity.set(&Collider3dSource::default()).unwrap();
            entity
                .set(&CameraSource {
                    order: if depth == 999 { 0 } else { 2 },
                    ..CameraSource::pbr_3d()
                })
                .unwrap();
        }
        entities.push(entity);
    }

    let mut cycle_a = SceneEntity::new(entity_id(2001), "CycleA");
    cycle_a.parent = Some(entity_id(2002));
    cycle_a.set(&Visibility::Inherited).unwrap();
    let mut cycle_b = SceneEntity::new(entity_id(2002), "CycleB");
    cycle_b.parent = Some(entity_id(2001));
    cycle_b.set(&Transform::IDENTITY).unwrap();
    cycle_b.set(&PointLight::default()).unwrap();
    entities.push(cycle_a);
    entities.push(cycle_b);

    let mut forward_doc =
        SceneDocument::new("4a66a71f-f13a-4d5b-8c0c-b561f783839b".parse().unwrap());
    forward_doc.entities = entities.clone();
    let mut reverse_doc = forward_doc.clone();
    reverse_doc.entities.reverse();

    let forward = Preview3dParityReport::inspect_document(
        &forward_doc,
        Preview3dViewMode::GameCamera,
        RenderQualityTier::High,
    );
    let reverse = Preview3dParityReport::inspect_document(
        &reverse_doc,
        Preview3dViewMode::GameCamera,
        RenderQualityTier::High,
    );
    assert_eq!(forward, reverse);
    assert_eq!(forward.authored_camera_count, 2);
    assert_eq!(forward.authored_light_count, 2);
    assert_eq!(
        forward.camera,
        Preview3dCameraStatus::AuthoredEntity {
            entity: entity_id(2000),
            name: "Node1999".to_owned(),
            order: 2,
        }
    );
    assert_eq!(forward.proxies.len(), 1);
    assert_eq!(forward.proxies[0].entity, entity_id(2000));
}
