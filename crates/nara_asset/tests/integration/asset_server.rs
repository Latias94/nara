use nara_asset as asset_api;
use nara_asset::{
    AssetDatabaseError, AssetError, AssetPathScope, AssetRecord, AssetRef, AssetRefError,
    AssetRefExportPolicy, AssetRefExt, AssetServer, AssetSourceKind, AssetSourcePath,
    ImportedProductId, ProjectAssetDatabase,
};

#[path = "../support/asset_server.rs"]
mod fixtures;
use fixtures::{auxiliary, product, source_record};

#[test]
fn product_handle_lookup_preserves_existing_type_claims_without_catalogue_mutation() {
    let mut server = AssetServer::new();
    let primary = product(1, ImportedProductId::PRIMARY);
    let selected = product(1, auxiliary());
    let absent = product(2, ImportedProductId::PRIMARY);
    let primary_handle = server.reserve_product::<String>(primary).unwrap();
    let selected_handle = server.reserve_product::<u32>(selected).unwrap();
    let untyped = server
        .reserve_record_id(&AssetRecord::new(
            product(3, ImportedProductId::PRIMARY).source_id(),
            AssetSourcePath::new("textures/untyped.png").unwrap(),
            AssetSourceKind::Image,
        ))
        .unwrap();
    let before = server.clone();
    assert_eq!(
        server.get_product_handle::<String>(primary),
        Some(primary_handle)
    );
    assert_eq!(
        server.get_product_handle::<u32>(selected),
        Some(selected_handle)
    );
    assert_eq!(server.get_product_handle::<u32>(primary), None);
    assert_eq!(server.get_product_handle::<String>(selected), None);
    assert_eq!(server.get_product_handle::<String>(absent), None);
    assert_eq!(
        server.get_product_handle::<String>(product(3, ImportedProductId::PRIMARY)),
        None
    );
    assert_eq!(server.get_handle::<String>(untyped), None);
    assert_eq!(server, before);
}

#[test]
fn lookup_claims_an_existing_untyped_primary_without_allocating_another_identity() {
    let mut server = AssetServer::new();
    let reference = product(1, ImportedProductId::PRIMARY);
    let id = server.reserve_record_id(&source_record()).unwrap();
    let baseline = server.clone();
    assert_eq!(server.get_handle::<String>(id), None);

    let handle = server.resolve_product::<String>(reference).unwrap();

    assert_eq!(handle.id(), id);
    assert_eq!(server.get_handle::<String>(id), Some(handle));
    assert_eq!(baseline.get_handle::<String>(id), None);
    assert_ne!(server, baseline);
    let claimed = server.clone();
    assert_eq!(server.reserve_product::<String>(reference), Ok(handle));
    assert_eq!(server, claimed);
}

#[test]
fn independently_reserved_path_and_product_cannot_be_merged_by_a_source_record() {
    let mut server = AssetServer::new();
    let record = source_record();
    let reference = product(1, ImportedProductId::PRIMARY);
    let path_handle = server.reserve::<String>(record.path().as_str()).unwrap();
    let product_handle = server.reserve_product::<String>(reference).unwrap();
    assert_ne!(path_handle, product_handle);
    let baseline = server.clone();
    let conflict = AssetError::ConflictingAssetIdentity {
        path: record.path().clone(),
        stable_id: reference.source_id(),
    };

    assert_eq!(server.reserve_record_id(&record), Err(conflict.clone()));
    assert_eq!(server, baseline);
    assert_eq!(server.reserve_record::<String>(&record), Err(conflict));
    assert_eq!(server, baseline);
    assert_eq!(server.product(path_handle.id()), None);
    assert_eq!(server.path(product_handle.id()), None);
}

#[test]
fn reverse_export_preserves_auxiliary_and_pathless_primary_product_identity() {
    let mut server = AssetServer::new();
    for selection in [ImportedProductId::PRIMARY, auxiliary()] {
        let reference = product(1, selection);
        let handle = server.reserve_product::<String>(reference).unwrap();
        let baseline = server.clone();
        assert_eq!(
            AssetRef::from_handle(&server, handle, &AssetPathScope::ROOT),
            Ok(AssetRef::Product(reference))
        );
        for policy in [
            AssetRefExportPolicy::Path,
            AssetRefExportPolicy::StableIdWhenKnown,
        ] {
            let exported =
                AssetRef::from_handle_with_policy(&server, handle, &AssetPathScope::ROOT, policy)
                    .unwrap();
            assert_eq!(exported, AssetRef::Product(reference));
            assert_eq!(
                exported.resolve::<String>(&mut server, &AssetPathScope::ROOT),
                Ok(handle)
            );
            assert_eq!(server, baseline);
        }
        assert_eq!(server.product(handle.id()), Some(reference));
        assert_eq!(server.path(handle.id()), None);
    }
}

#[test]
fn source_bound_primary_exports_keep_the_source_policy_and_database_requirement() {
    let mut server = AssetServer::new();
    let record = source_record();
    let reference = product(1, ImportedProductId::PRIMARY);
    let handle = server.reserve_product::<String>(reference).unwrap();
    assert_eq!(server.reserve_record::<String>(&record), Ok(handle));
    assert_eq!(
        AssetRef::from_handle(&server, handle, &AssetPathScope::ROOT),
        Ok(AssetRef::path(record.path().as_str()).unwrap())
    );
    assert_eq!(
        AssetRef::from_handle_with_policy(
            &server,
            handle,
            &AssetPathScope::ROOT,
            AssetRefExportPolicy::StableIdWhenKnown,
        ),
        Ok(AssetRef::StableId(reference.source_id()))
    );
    let selected = product(1, auxiliary());
    let auxiliary_handle = server.reserve_product::<String>(selected).unwrap();
    for policy in [
        AssetRefExportPolicy::Path,
        AssetRefExportPolicy::StableIdWhenKnown,
    ] {
        assert_eq!(
            AssetRef::from_handle_with_policy(
                &server,
                auxiliary_handle,
                &AssetPathScope::ROOT,
                policy,
            ),
            Ok(AssetRef::Product(selected))
        );
    }
    assert_eq!(server.path(auxiliary_handle.id()), None);
    let baseline = server.clone();
    assert_eq!(
        AssetRef::StableId(reference.source_id())
            .resolve::<String>(&mut server, &AssetPathScope::ROOT),
        Err(AssetRefError::MissingProjectDatabase(reference.source_id()))
    );
    assert_eq!(
        AssetRef::Product(reference).resolve_with_database::<String>(
            &mut server,
            ProjectAssetDatabase::default().resolver(&AssetPathScope::ROOT),
        ),
        Err(AssetRefError::Database(
            AssetDatabaseError::UnknownStableId(reference.source_id())
        ))
    );
    assert_eq!(server, baseline);
}

#[test]
fn cloned_catalogues_keep_product_indices_path_aliases_and_type_claims_independent() {
    let mut original = AssetServer::new();
    let primary = product(1, ImportedProductId::PRIMARY);
    let selected = product(1, auxiliary());
    let primary_handle = original.reserve_product::<String>(primary).unwrap();
    let selected_handle = original.reserve_product::<String>(selected).unwrap();
    let untyped = original
        .reserve_record_id(&AssetRecord::new(
            product(2, ImportedProductId::PRIMARY).source_id(),
            AssetSourcePath::new("textures/untyped.png").unwrap(),
            AssetSourceKind::Image,
        ))
        .unwrap();
    let baseline = original.clone();
    let mut clone = original.clone();
    assert_eq!(original, clone);

    let new_reference = product(3, auxiliary());
    let clone_new = clone.reserve_product::<String>(new_reference).unwrap();
    assert_eq!(original, baseline);
    assert_eq!(original.product(clone_new.id()), None);
    let original_new = original.reserve_product::<String>(new_reference).unwrap();
    assert_ne!(original_new, clone_new);
    assert_eq!(clone.product(original_new.id()), None);

    assert_eq!(
        original.reserve_record::<String>(&source_record()),
        Ok(primary_handle)
    );
    assert_eq!(clone.path(primary_handle.id()), None);
    assert_eq!(baseline.path(primary_handle.id()), None);
    assert_eq!(original.claim::<String>(untyped).unwrap().id(), untyped);
    assert_eq!(clone.claim::<u32>(untyped).unwrap().id(), untyped);
    assert_eq!(baseline.get_handle::<String>(untyped), None);
    assert_eq!(baseline.get_handle::<u32>(untyped), None);
    assert_eq!(original.get_handle::<u32>(untyped), None);
    assert_eq!(clone.get_handle::<String>(untyped), None);
    assert_eq!(
        original.resolve_product::<String>(selected),
        Ok(selected_handle)
    );
    assert_eq!(
        clone.resolve_product::<String>(selected),
        Ok(selected_handle)
    );
    assert_eq!(original.product(primary_handle.id()), Some(primary));
    assert_eq!(clone.product(primary_handle.id()), Some(primary));
    assert_ne!(original, clone);
}
