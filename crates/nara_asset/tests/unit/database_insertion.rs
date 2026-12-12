use super::*;

#[test]
fn exact_removal_preserves_foreign_records_and_releases_every_identity_index() {
    let own = AssetRecord::new(
        "2f0d71c7-14fc-4ed4-b48b-1c61bba8b97f"
            .parse::<AssetId>()
            .unwrap(),
        AssetSourcePath::new("textures/Icon.png").unwrap(),
        AssetSourceKind::Image,
    );
    let foreign = AssetRecord::new(
        "4e438770-1757-44f0-bbeb-6237cd6768ab"
            .parse::<AssetId>()
            .unwrap(),
        AssetSourcePath::new("textures/foreign.png").unwrap(),
        AssetSourceKind::Image,
    );
    let mut database = ProjectAssetDatabase::default();
    database.insert(own.clone()).unwrap();
    database.insert(foreign.clone()).unwrap();
    let wrong_kind = AssetRecord::new(own.stable_id(), own.path().clone(), AssetSourceKind::Scene);
    let before = database.clone();
    assert!(!database.remove_exact(&wrong_kind));
    assert_eq!(database, before);
    assert!(database.remove_exact(&own));
    assert!(!database.remove_exact(&own));
    assert_eq!(database.records().collect::<Vec<_>>(), vec![&foreign]);
    assert_eq!(database.record_for_stable_id(own.stable_id()), None);
    assert_eq!(
        database.record_for_stable_id(foreign.stable_id()),
        Some(&foreign)
    );

    let renamed = AssetRecord::new(
        own.stable_id(),
        AssetSourcePath::new("textures/icon.png").unwrap(),
        AssetSourceKind::Image,
    );
    database.insert(renamed.clone()).unwrap();
    assert_eq!(database.record_for_path(renamed.path()), Some(&renamed));
}

#[test]
fn insertion_preflight_checks_collisions_without_mutation_or_reservation() {
    let first_id = "2f0d71c7-14fc-4ed4-b48b-1c61bba8b97f"
        .parse::<AssetId>()
        .unwrap();
    let second_id = "4e438770-1757-44f0-bbeb-6237cd6768ab"
        .parse::<AssetId>()
        .unwrap();
    let first = AssetRecord::new(
        first_id,
        AssetSourcePath::new("textures/Icon.png").unwrap(),
        AssetSourceKind::Image,
    );
    let mut database = ProjectAssetDatabase::default();
    database.insert(first.clone()).unwrap();
    let original = database.clone();
    assert!(matches!(
        database.validate_insert(&first),
        Err(AssetDatabaseError::DuplicatePath { .. })
    ));
    assert!(matches!(
        database.validate_insert(&AssetRecord::new(
            first_id,
            AssetSourcePath::new("textures/other.png").unwrap(),
            AssetSourceKind::Image
        )),
        Err(AssetDatabaseError::DuplicateStableId { .. })
    ));
    assert!(matches!(
        database.validate_insert(&AssetRecord::new(
            second_id,
            AssetSourcePath::new("textures/icon.png").unwrap(),
            AssetSourceKind::Image
        )),
        Err(AssetDatabaseError::CaseInsensitivePathCollision { .. })
    ));
    assert_eq!(database, original);
    let accepted = AssetRecord::new(
        second_id,
        AssetSourcePath::new("textures/new.png").unwrap(),
        AssetSourceKind::Image,
    );
    assert_eq!(database.validate_insert(&accepted), Ok(()));
    assert_eq!(database, original);
    database.insert(accepted.clone()).unwrap();
    assert_eq!(database.record_for_stable_id(second_id), Some(&accepted));
    assert_eq!(database.len(), 2);
}
