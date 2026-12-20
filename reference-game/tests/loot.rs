#![cfg(all(
    feature = "desktop",
    any(target_os = "linux", target_os = "macos", windows)
))]

use nara::reflect::{Schema, runtime_wire::decode_json};
use nara_cook::delivery::{DeliveryRequirement, verify_target_delivery};
use nara_reference_game::{LootDropEntry, sample_drop};

#[test]
fn weighted_tickets_wrap_and_skip_disabled_rows() {
    let drops = [
        LootDropEntry {
            item_id: 1,
            weight: 0,
        },
        LootDropEntry {
            item_id: 2,
            weight: 2,
        },
        LootDropEntry {
            item_id: 3,
            weight: 1,
        },
    ];
    assert_eq!(sample_drop(&[], 0), None);
    assert_eq!(sample_drop(&drops[..1], 0), None);
    for (ticket, expected) in [2, 2, 3, 2, 2, 3].into_iter().enumerate() {
        let drop = sample_drop(&drops, ticket as u64).unwrap();
        assert_eq!(drop.item_id, expected);
        assert_eq!(
            LootDropEntry::decode_postcard(&drop.encode_postcard().unwrap()).unwrap(),
            *drop
        );
    }
    let large = [
        LootDropEntry {
            item_id: 4,
            weight: u32::MAX,
        },
        drops[1],
    ];
    assert_eq!(sample_drop(&large, u64::from(u32::MAX)), Some(&drops[1]));
}

#[test]
fn supply_delivery_depends_on_the_runtime_reader_only() {
    let schema = LootDropEntry::type_schema().unwrap();
    let id = schema.id().as_str();
    let version = schema.version().get();
    let layout = *schema.postcard_schema_hash().as_bytes();
    let requirements = [DeliveryRequirement::Component {
        asset: "supply-drops",
        component_id: id,
        version,
        layout_fingerprint: layout,
    }];

    for target in ["desktop", "web-wasm"] {
        // Decode the public TargetCapabilityManifest wire format through the game facade.
        let descriptor = format!(
            r#"{{
            "target":"{target}", "host":"desktop", "source":"night-relay", "purpose":"runtime",
            "schema_providers":[{{"owner":"night-relay","components":[{{
                "component_id":"{id}", "version":{version},
                "layout_fingerprint":{layout:?}, "supported_roles":["runtime"]
            }}]}}], "products":[],
            "tools":[{{"owner":"night-relay","tool_id":"supply-panel",
                "menu_label":"Loot","description":"Supply weights"}}]
        }}"#
        );
        let mut manifest = decode_json(descriptor.as_bytes()).unwrap();
        verify_target_delivery(&manifest, &requirements).unwrap();
        let fingerprint = manifest.content_fingerprint();
        manifest.tools[0].menu_label = Some("Supply Drops".into());
        manifest.tools[0].description = Some("Compare odds".into());
        manifest.tools[0].window_geometry_hint = Some("right".into());
        assert_eq!(manifest.content_fingerprint(), fingerprint);
        manifest.tools.clear();
        assert_eq!(manifest.content_fingerprint(), fingerprint);
        verify_target_delivery(&manifest, &requirements).unwrap();

        manifest.schema_providers[0].components.clear();
        assert_ne!(manifest.content_fingerprint(), fingerprint);
        let error = verify_target_delivery(&manifest, &requirements).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "supply-drops -> night-relay.LootDropEntry@1 -> target '{target}' lacks reader"
            )
        );
    }
}
