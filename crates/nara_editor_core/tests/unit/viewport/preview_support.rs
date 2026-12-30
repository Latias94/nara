use std::collections::BTreeSet;

use nara_core::EntityUuid;
use nara_reflect::{ComponentSchemaVersion, ComponentTypeId, ComponentValue, Schema as _};
use nara_render_data::{
    DirectionalLight2d, Emissive2d, LightInfluence2d, LightOccluder2d, LightOccluderOptions2d,
    LightOccluderShape2d, LightReceiver2d, LightShadow2d, LightSurface2d, LightTransmittance2d,
    Lighting2d, LightingRaster2d, LocalLightOptics2d, ParticleEmitter2d, PointLight2d, SpotLight2d,
    TilemapOccluderSource2d, Unlit2d,
};
use nara_scene::{
    authoring::{ColliderSource, SceneComponent, SceneDocument, SceneEntity, SpriteSource},
    components::TilemapSource,
    spatial::{RenderOrder2d, Transform},
};

use super::{
    Preview2dSupportLevel, Preview2dSupportReport, preview_2d_capabilities, preview_2d_capability,
};

fn entity_id(suffix: u16) -> EntityUuid {
    format!("80b87da8-b82a-4a5f-90d0-ab6ea378{suffix:04x}")
        .parse()
        .unwrap()
}

#[test]
fn manifest_has_unique_entries_with_nonempty_reasons() {
    let mut seen = BTreeSet::new();
    for entry in preview_2d_capabilities() {
        assert!(
            seen.insert(entry.component_id),
            "duplicate capability entry for {}",
            entry.component_id
        );
        assert!(
            !entry.reason.trim().is_empty(),
            "missing reason for {}",
            entry.component_id
        );
    }
    for supported in [
        Transform::COMPONENT_ID,
        RenderOrder2d::COMPONENT_ID,
        SpriteSource::COMPONENT_ID,
        TilemapSource::COMPONENT_ID,
        PointLight2d::COMPONENT_ID,
        SpotLight2d::COMPONENT_ID,
        DirectionalLight2d::COMPONENT_ID,
        LightOccluder2d::COMPONENT_ID,
        LightOccluderShape2d::COMPONENT_ID,
        LightShadow2d::COMPONENT_ID,
        LightInfluence2d::COMPONENT_ID,
        LightReceiver2d::COMPONENT_ID,
        LightOccluderOptions2d::COMPONENT_ID,
        LocalLightOptics2d::COMPONENT_ID,
        LightSurface2d::COMPONENT_ID,
        Emissive2d::COMPONENT_ID,
        LightTransmittance2d::COMPONENT_ID,
        LightingRaster2d::COMPONENT_ID,
        TilemapOccluderSource2d::COMPONENT_ID,
        Unlit2d::COMPONENT_ID,
        Lighting2d::COMPONENT_ID,
    ] {
        assert_eq!(
            preview_2d_capability(supported).map(|entry| entry.support),
            Some(Preview2dSupportLevel::Supported),
            "{supported} must be marked Supported"
        );
    }
}

#[test]
fn report_distinguishes_supported_overlay_play_only_and_unknown_2d_components() {
    let mut doc = SceneDocument::new("3a66a71f-f13a-4d5b-8c0c-b561f7838399".parse().unwrap());
    let mut lamp = SceneEntity::new(entity_id(1), "Lamp");
    lamp.set(&Transform::IDENTITY).unwrap();
    lamp.set(&SpriteSource::default()).unwrap();
    lamp.set(&PointLight2d::default()).unwrap();
    lamp.set(&SpotLight2d::default()).unwrap();
    lamp.set(&DirectionalLight2d::default()).unwrap();
    lamp.set(&LightOccluder2d::default()).unwrap();
    lamp.set(&LightOccluderShape2d::Rect).unwrap();
    lamp.set(&LightShadow2d::default()).unwrap();
    lamp.set(&LightInfluence2d::default()).unwrap();
    lamp.set(&LightReceiver2d::default()).unwrap();
    lamp.set(&LightOccluderOptions2d::default()).unwrap();
    lamp.set(&LocalLightOptics2d::default()).unwrap();
    lamp.set(&LightSurface2d::default()).unwrap();
    lamp.set(&Emissive2d::default()).unwrap();
    lamp.set(&LightTransmittance2d::default()).unwrap();
    lamp.set(&LightingRaster2d::default()).unwrap();
    lamp.set(&TilemapOccluderSource2d::default()).unwrap();
    lamp.set(&Unlit2d).unwrap();
    lamp.set(&Lighting2d::default()).unwrap();
    lamp.set(&ColliderSource::default()).unwrap();

    let mut fx = SceneEntity::new(entity_id(2), "Particles");
    fx.set(&Transform::IDENTITY).unwrap();
    fx.set(&ParticleEmitter2d::default()).unwrap();
    fx.components.insert(
        ComponentTypeId::new("nara.CustomEffect2d"),
        SceneComponent::known(ComponentSchemaVersion::ONE, ComponentValue::Bool(true)),
    );
    // 3D components must not appear in the 2D unsupported list.
    fx.components.insert(
        ComponentTypeId::new("nara.DirectionalLight"),
        SceneComponent::known(ComponentSchemaVersion::ONE, ComponentValue::Bool(true)),
    );
    doc.entities = vec![lamp, fx];

    let report = Preview2dSupportReport::inspect_document(&doc);
    assert!(
        report
            .supported_components
            .contains(&PointLight2d::COMPONENT_ID.to_owned())
    );
    assert!(
        report
            .overlay_components
            .contains(&ColliderSource::COMPONENT_ID.to_owned())
    );
    assert!(report.has_unsupported());
    assert_eq!(report.unsupported.len(), 2);
    assert_eq!(report.unsupported[0].component_id, "nara.CustomEffect2d");
    assert_eq!(report.unsupported[0].entity_ids, vec![entity_id(2)]);
    assert_eq!(
        report.unsupported[1].component_id,
        ParticleEmitter2d::COMPONENT_ID
    );
    assert_eq!(report.unsupported[1].entity_ids, vec![entity_id(2)]);
    assert_eq!(
        report.unsupported[1].support,
        Preview2dSupportLevel::PlayOnly
    );
    let summary = report.summary().expect("unsupported summary");
    assert!(summary.contains(ParticleEmitter2d::COMPONENT_ID));
    assert!(summary.contains("nara.CustomEffect2d"));
}
