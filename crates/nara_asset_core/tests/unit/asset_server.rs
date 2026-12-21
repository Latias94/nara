use std::collections::HashSet;

use super::*;
use crate::{
    AssetPathScope, AssetRecord, AssetRef, AssetRefError, AssetRefExt, AssetSourceKind, Assets,
};

fn product(source: u128, selection: ImportedProductId) -> AssetProductRef {
    AssetProductRef::new(
        AssetId::try_from_uuid(uuid::Uuid::from_u128(source)).unwrap(),
        selection,
    )
}

fn auxiliary() -> ImportedProductId {
    ImportedProductId::parse_subproduct("011a8cc0-343a-4b95-8adb-3aa6d81977ed").unwrap()
}

fn source_record() -> AssetRecord {
    AssetRecord::new(
        product(1, ImportedProductId::PRIMARY).source_id(),
        AssetSourcePath::new("textures/player.png").unwrap(),
        AssetSourceKind::Image,
    )
}

impl AssetServer {
    #[must_use]
    pub(crate) fn id_for_stable_id(&self, stable_id: AssetId) -> Option<AssetHandleId> {
        let primary = AssetProductRef::primary(stable_id);
        self.products.get(&primary).copied()
    }
}

#[test]
fn unknown_products_and_wrong_types_leave_the_catalogue_unchanged() {
    let mut server = AssetServer::new();
    let primary = product(1, ImportedProductId::PRIMARY);
    let selected = product(1, auxiliary());
    let primary_handle = server.reserve_product::<String>(primary).unwrap();
    let selected_handle = server.reserve_product::<String>(selected).unwrap();
    let baseline = server.clone();

    for unknown in [
        product(2, ImportedProductId::PRIMARY),
        product(2, auxiliary()),
        product(
            1,
            ImportedProductId::parse_subproduct("a84ad884-46f9-4178-b0b1-711e851c201c").unwrap(),
        ),
    ] {
        assert_eq!(
            server.resolve_product::<String>(unknown),
            Err(AssetError::UnknownProduct(unknown))
        );
        assert_eq!(server, baseline);
        assert_eq!(
            AssetRef::Product(unknown).resolve::<u32>(&mut server, &AssetPathScope::ROOT),
            Err(AssetRefError::Asset(AssetError::UnknownProduct(unknown)))
        );
        assert_eq!(server, baseline);
    }
    for (reference, handle) in [(primary, primary_handle), (selected, selected_handle)] {
        let mismatch = AssetError::AssetTypeMismatch {
            id: handle.id(),
            existing: std::any::type_name::<String>(),
            requested: std::any::type_name::<u32>(),
        };
        assert_eq!(
            server.reserve_product::<u32>(reference),
            Err(mismatch.clone())
        );
        assert_eq!(server, baseline);
        assert_eq!(
            server.resolve_product::<u32>(reference),
            Err(mismatch.clone())
        );
        assert_eq!(server, baseline);
        assert_eq!(
            AssetRef::Product(reference).resolve::<u32>(&mut server, &AssetPathScope::ROOT),
            Err(AssetRefError::Asset(mismatch.clone()))
        );
        assert_eq!(server, baseline);
        assert_eq!(
            AssetRef::from_handle(
                &server,
                Handle::<u32>::new(handle.id()),
                &AssetPathScope::ROOT,
            ),
            Err(AssetRefError::Asset(mismatch))
        );
        assert_eq!(server, baseline);
    }
}

#[test]
fn primary_product_and_source_record_share_handles_in_both_orders() {
    let reference = product(1, ImportedProductId::PRIMARY);
    let record = source_record();
    for product_first in [false, true] {
        let mut server = AssetServer::new();
        let first = if product_first {
            server.reserve_product::<String>(reference).unwrap()
        } else {
            server.reserve_record::<String>(&record).unwrap()
        };

        assert_eq!(server.reserve_record::<String>(&record), Ok(first));
        assert_eq!(server.reserve_product::<String>(reference), Ok(first));
        assert_eq!(server.reserve_record_id(&record), Ok(first.id()));
        let baseline = server.clone();
        assert_eq!(server.resolve_product::<String>(reference), Ok(first));
        assert_eq!(server.product(first.id()), Some(reference));
        assert_eq!(server.path(first.id()), Some(record.path()));
        assert_eq!(server.stable_id(first.id()), Some(reference.source_id()));
        assert_eq!(
            server.id_for_stable_id(reference.source_id()),
            Some(first.id())
        );
        assert_eq!(server, baseline);
    }
}

#[test]
fn source_path_alias_joins_its_primary_product_without_changing_handle() {
    let mut server = AssetServer::new();
    let record = source_record();
    let reference = product(1, ImportedProductId::PRIMARY);
    let handle = server.reserve::<String>(record.path().as_str()).unwrap();
    assert_eq!(server.product(handle.id()), None);

    assert_eq!(server.reserve_record::<String>(&record), Ok(handle));
    assert_eq!(server.reserve_product::<String>(reference), Ok(handle));
    assert_eq!(server.product(handle.id()), Some(reference));
    assert_eq!(server.id_for_path(record.path()), Some(handle.id()));
}

#[test]
fn relocating_a_primary_source_checks_both_paths_and_preserves_product_handles() {
    let original = source_record();
    let moved = AssetRecord::new(
        original.stable_id(),
        AssetSourcePath::new("textures/renamed.png").unwrap(),
        AssetSourceKind::Image,
    );
    let primary = product(1, ImportedProductId::PRIMARY);
    let selected = product(1, auxiliary());
    let mut server = AssetServer::new();
    let handle = server.reserve_record::<String>(&original).unwrap();
    let auxiliary_handle = server.reserve_product::<u32>(selected).unwrap();

    let baseline = server.clone();
    assert!(matches!(
        server.relocate_primary_source(moved.path(), &moved),
        Err(AssetError::ConflictingAssetIdentity { .. })
    ));
    assert_eq!(server, baseline);
    let mut occupied = baseline.clone();
    let destination = occupied.reserve_path_id(moved.path().clone()).unwrap();
    let occupied_baseline = occupied.clone();
    assert_eq!(
        occupied.relocate_primary_source(original.path(), &moved),
        Err(AssetError::PathAlreadyBound {
            path: moved.path().clone(),
            existing_id: destination,
            requested_id: handle.id(),
        })
    );
    assert_eq!(occupied, occupied_baseline);

    server
        .relocate_primary_source(original.path(), &moved)
        .unwrap();
    assert_eq!(server.id_for_path(original.path()), None);
    assert_eq!(server.id_for_path(moved.path()), Some(handle.id()));
    assert_eq!(server.path(handle.id()), Some(moved.path()));
    assert_eq!(server.reserve_record::<String>(&moved), Ok(handle));
    assert_eq!(server.get_product_handle::<String>(primary), Some(handle));
    assert_eq!(server.get_product_handle::<u32>(primary), None);
    assert_eq!(
        server.get_product_handle::<u32>(selected),
        Some(auxiliary_handle)
    );
    assert_eq!(server.path(auxiliary_handle.id()), None);
}

#[test]
fn product_ids_are_scoped_by_source_and_distinguish_primary_from_auxiliary() {
    let mut server = AssetServer::new();
    let primary = product(1, ImportedProductId::PRIMARY);
    let selected = product(1, auxiliary());
    let other_primary = product(2, ImportedProductId::PRIMARY);
    let other_selected = product(2, auxiliary());
    let primary_handle = server.reserve_product::<String>(primary).unwrap();
    let selected_handle = server.reserve_product::<u32>(selected).unwrap();
    let other_primary_handle = server.reserve_product::<String>(other_primary).unwrap();
    let other_selected_handle = server.reserve_product::<u32>(other_selected).unwrap();

    assert_eq!(
        [
            primary_handle.id(),
            selected_handle.id(),
            other_primary_handle.id(),
            other_selected_handle.id(),
        ]
        .into_iter()
        .collect::<HashSet<_>>()
        .len(),
        4
    );
    for (reference, id) in [
        (primary, primary_handle.id()),
        (selected, selected_handle.id()),
        (other_primary, other_primary_handle.id()),
        (other_selected, other_selected_handle.id()),
    ] {
        assert_eq!(server.product(id), Some(reference));
        assert_eq!(server.path(id), None);
    }
    assert_eq!(server.stable_id(selected_handle.id()), None);
    assert_eq!(server.stable_id(other_selected_handle.id()), None);
    assert_eq!(
        server.id_for_stable_id(primary.source_id()),
        Some(primary_handle.id())
    );
    assert_eq!(
        server.id_for_stable_id(other_primary.source_id()),
        Some(other_primary_handle.id())
    );
    assert_eq!(server.get_handle::<u32>(primary_handle.id()), None);
    assert_eq!(server.get_handle::<String>(selected_handle.id()), None);
}

#[test]
fn a_conflicting_product_type_does_not_add_a_source_path() {
    let mut server = AssetServer::new();
    let record = source_record();
    let reference = product(1, ImportedProductId::PRIMARY);
    let handle = server.reserve_product::<String>(reference).unwrap();
    let baseline = server.clone();

    assert!(matches!(
        server.reserve_record::<u32>(&record),
        Err(AssetError::AssetTypeMismatch { id, .. }) if id == handle.id()
    ));
    assert_eq!(server, baseline);
    assert_eq!(server.path(handle.id()), None);
    assert_eq!(server.id_for_path(record.path()), None);
    assert_eq!(server.reserve_record::<String>(&record), Ok(handle));
}

#[test]
fn product_identity_does_not_imply_asset_residency() {
    let mut server = AssetServer::new();
    let reference = product(1, auxiliary());
    let handle = server.reserve_product::<String>(reference).unwrap();
    let baseline = server.clone();
    let mut assets = Assets::<String>::default();

    assert_eq!(server.stable_id(handle.id()), None);
    assert_eq!(server.id_for_stable_id(reference.source_id()), None);
    assert_eq!(assets.get(handle), None);
    assert_eq!(server.resolve_product::<String>(reference), Ok(handle));
    assert_eq!(assets.get(handle), None);
    assets.insert(handle, String::from("prepared by the concrete owner"));
    assert_eq!(
        assets.get(handle).map(String::as_str),
        Some("prepared by the concrete owner")
    );
    assert_eq!(server, baseline);
}

#[test]
fn retiring_procedural_assets_releases_claims_and_tombstones() {
    let mut server = AssetServer::new();
    let mut states = crate::AssetStates::new();
    let mut events = crate::AssetEvents::new();
    let mut assets = crate::Assets::default();
    for i in 0..10_000u32 {
        let handle = server.reserve_anonymous().unwrap();
        assets
            .commit_loaded(handle, i, &mut states, &mut events)
            .unwrap();
        if i % 2 == 0 {
            assets
                .remove_with_state(handle, &mut states, &mut events)
                .unwrap();
            assert!(server.get_handle::<u32>(handle.id()).is_some());
        }
        assert_eq!(
            assets
                .retire(handle, &mut server, &mut states, &mut events)
                .unwrap(),
            (i % 2 != 0).then_some(i)
        );
        assert!(server.type_claims.is_empty());
        assert!(states.is_empty());
    }
}
