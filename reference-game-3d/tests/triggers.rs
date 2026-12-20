#![cfg(all(
    feature = "desktop",
    any(target_os = "linux", target_os = "macos", windows)
))]

use nara::{
    asset::AssetProductRef,
    prelude::{Schema, Vec3},
};
use nara_cook::delivery::{
    DeliveryRequirement, ProductContract, ProductContractRegistry, ProductContractTarget,
    ProductValidationOutcome, verify_target_delivery,
};
use nara_manifest::{
    ComponentCapability, ProductCapability, SchemaProvider, TargetCapabilityManifest,
    TargetProfileId, TargetRole,
};
use nara_reference_game_3d::VaultTriggerZone;
use std::sync::Arc;

fn zone() -> VaultTriggerZone {
    VaultTriggerZone {
        center: Vec3::new(1., 2., -3.),
        half_extents: Vec3::new(1., 2., 0.5),
        action: "escape".into(),
    }
}

#[test]
fn trigger_queries_include_faces_and_reject_invalid_bounds() {
    let mut zone = zone();
    for point in [
        zone.center,
        zone.center + zone.half_extents,
        zone.center - zone.half_extents,
    ] {
        assert_eq!(zone.action_at(point), Some("escape"));
    }
    assert_eq!(zone.action_at(zone.center + Vec3::Z), None);
    assert_eq!(zone.action_at(Vec3::NAN), None);
    zone.half_extents.x = -1.;
    assert_eq!(zone.action_at(zone.center), None);
    zone.half_extents.x = f32::INFINITY;
    assert_eq!(zone.action_at(zone.center), None);
}

#[test]
fn vault_delivery_checks_the_zone_then_its_custom_product() {
    let schema = VaultTriggerZone::type_schema().unwrap();
    let version = schema.version().get();
    let layout = *schema.postcard_schema_hash().as_bytes();
    let id = schema.id().as_str();
    let contract = ProductContract {
        stable_kind: "relay-vault.triggers".into(),
        tag: *b"VTRG",
        version,
        supported_targets: vec![ProductContractTarget::Host],
        validate_payload: Arc::new(|bytes| {
            let trigger = VaultTriggerZone::decode_postcard(bytes).map_err(|e| e.to_string())?;
            if trigger.action.trim().is_empty() || trigger.action_at(trigger.center).is_none() {
                return Err("invalid trigger zone".into());
            }
            Ok(())
        }),
    };
    let mut registry = ProductContractRegistry::default();
    registry.register(contract.clone()).unwrap();
    let payload = zone().encode_postcard().unwrap();
    let product = AssetProductRef::primary("0193f300-657f-7000-8000-000000000101".parse().unwrap());
    assert_eq!(
        registry
            .validate_product(
                "vault.triggers",
                product,
                contract.entry_kind(),
                Some(&payload),
                ProductContractTarget::Host,
            )
            .unwrap(),
        ProductValidationOutcome::FullContractVerified
    );
    let requirements = [
        DeliveryRequirement::Component {
            asset: "vault-lighting.scene.ron",
            component_id: id,
            version,
            layout_fingerprint: layout,
        },
        DeliveryRequirement::Product {
            asset: "vault.triggers",
            kind: &contract.stable_kind,
            writer_version: version,
        },
    ];
    let targets = ["desktop", "web-wasm"].map(|name| TargetProfileId::new(name).unwrap());
    for target in &targets {
        let mut manifest = TargetCapabilityManifest {
            target: target.clone(),
            host: "desktop".into(),
            source: "relay-vault".into(),
            purpose: TargetRole::Runtime,
            schema_providers: vec![SchemaProvider {
                owner: "relay-vault".into(),
                components: vec![ComponentCapability {
                    component_id: id.into(),
                    version,
                    layout_fingerprint: layout,
                    supported_roles: [TargetRole::Runtime].into(),
                }],
            }],
            products: vec![ProductCapability {
                kind: contract.stable_kind.clone(),
                writer_version: version,
                reader_version: contract.version,
                supported_targets: targets.to_vec(),
            }],
            tools: vec![],
        };
        verify_target_delivery(&manifest, &requirements).unwrap();
        (contract.validate_payload)(&payload).unwrap();
        assert!((contract.validate_payload)(&payload[..payload.len() - 1]).is_err());
        let target = target.as_str();
        manifest.products[0].reader_version += 1;
        assert_eq!(
            verify_target_delivery(&manifest, &requirements)
                .unwrap_err()
                .to_string(),
            format!(
                "vault.triggers -> product 'relay-vault.triggers' writer v1 incompatible with target '{target}' reader v2"
            )
        );
        manifest.products[0]
            .supported_targets
            .retain(|profile| profile.as_str() != target);
        assert_eq!(
            verify_target_delivery(&manifest, &requirements)
                .unwrap_err()
                .to_string(),
            format!(
                "vault.triggers -> product 'relay-vault.triggers' writer v1 -> target '{target}' lacks reader"
            )
        );
        manifest.schema_providers[0].components[0].supported_roles = [TargetRole::EditorUi].into();
        assert_eq!(
            verify_target_delivery(&manifest, &requirements)
                .unwrap_err()
                .to_string(),
            format!(
                "vault-lighting.scene.ron -> relay-vault.VaultTriggerZone@1 -> target '{target}' lacks reader"
            )
        );
    }
}
