#![cfg(feature = "authoring")]
use nara_asset_core::NpakEntryKind;
use nara_asset_formats::authoring::{importer::ImportedProduct, *};

#[test]
fn direct_registry_checks_primary_and_named_product_limits() {
    let meta = AssetMeta::from_ron(r#"AssetMeta(id:"0193a100-1111-7000-8000-000000000001", importer:"test.size", settings:())"#).unwrap();
    let ctx = ImportContext::new(&meta, "host");
    for kind in [NpakEntryKind::Gameplay, NpakEntryKind::AiBundle] {
        let mut registry = ImporterRegistry::new();
        registry
            .register_adapter("test.size", "v1", move |_, ctx| {
                let bytes = vec![0; 17 << 20];
                if kind == NpakEntryKind::Gameplay {
                    return Ok(ImportedBundle::primary_only(
                        ctx.source_id(),
                        kind,
                        bytes,
                        vec![],
                    ));
                }
                let primary = ImportedBundle::primary_only(
                    ctx.source_id(),
                    NpakEntryKind::Raw,
                    vec![],
                    vec![],
                );
                ImportedBundle::new(
                    primary.primary().clone(),
                    vec![ImportedProduct::new(
                        ctx.named_subproduct("ai")?,
                        kind,
                        bytes,
                        vec![],
                    )],
                )
            })
            .unwrap();
        let rejected = |error: ImportError| {
            let ImportError::Adapter(source) = error else {
                panic!("{error}")
            };
            assert_eq!(
                source.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::FileTooLarge
            );
            assert!(source.to_string().contains(&format!("{kind:?}")));
        };
        rejected(registry.import(&[], &ctx).unwrap_err());
        #[cfg(all(feature = "project-import", any(unix, windows)))]
        rejected(registry.import_with_dependencies(&[], &ctx).unwrap_err());
    }
}
