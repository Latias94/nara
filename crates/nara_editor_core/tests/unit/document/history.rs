use super::*;
use crate::{EditorCommand, EditorDocument, EditorRegistry, EditorSession};

fn session() -> EditorSession {
    let mut scene = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
    scene.entities.push(SceneEntity::new(
        "fc46193e-2e80-4a44-934a-000000000001".parse().unwrap(),
        "Initial",
    ));
    EditorSession::new(
        EditorDocument::new(scene).unwrap(),
        EditorRegistry::default(),
    )
}

fn rename(session: &mut EditorSession, name: String) {
    let entity = session.document().scene().entities[0].id;
    assert!(
        session
            .apply(EditorCommand::Rename { entity, name })
            .unwrap()
    );
}

#[test]
fn eviction_preserves_the_saved_revision_at_the_undo_boundary() {
    let mut session = session();
    let folder = tempfile::tempdir().unwrap();
    rename(&mut session, "Saved edit".into());
    session
        .save_as(folder.path().join("saved.scene.ron"))
        .unwrap();
    for step in 0..HISTORY_LIMIT {
        rename(&mut session, format!("Edit {step}"));
    }
    for _ in 0..HISTORY_LIMIT {
        assert!(session.undo().unwrap());
    }
    assert!(!session.undo().unwrap());
    assert!(!session.is_dirty());
    assert_eq!(session.document().scene().entities[0].name, "Saved edit");

    rename(&mut session, "New branch".into());
    assert!(session.is_dirty());
    assert!(!session.redo().unwrap());
    assert!(session.undo().unwrap());
    assert!(!session.is_dirty());
}

#[test]
fn reloading_at_the_undo_boundary_keeps_the_nearest_redo_entries() {
    let mut session = session();
    let folder = tempfile::tempdir().unwrap();
    session
        .save_as(folder.path().join("saved.scene.ron"))
        .unwrap();
    for step in 0..HISTORY_LIMIT {
        rename(&mut session, format!("Edit {step}"));
    }
    for _ in 0..HISTORY_LIMIT {
        assert!(session.undo().unwrap());
    }
    let mut external = session.document().scene().clone();
    external.entities[0].name = "External".into();
    external
        .write(folder.path().join("saved.scene.ron"))
        .unwrap();
    let disk = EditorDocument::open(folder.path().join("saved.scene.ron")).unwrap();
    assert!(session.reload_sources(Some(disk), BTreeMap::new()).unwrap());
    assert_eq!(session.document().scene(), &external);
    assert!(!session.is_dirty());
    assert!(session.undo().unwrap());
    assert_eq!(session.document().scene().entities[0].name, "Initial");
    assert!(session.is_dirty());
    assert!(session.redo().unwrap());
    assert!(!session.is_dirty());
    for step in 0..HISTORY_LIMIT - 1 {
        assert!(session.redo().unwrap());
        assert_eq!(
            session.document().scene().entities[0].name,
            format!("Edit {step}")
        );
    }
    assert!(!session.redo().unwrap());
}

#[test]
fn reloading_discards_noop_redo_without_evicting_valid_edits_or_moving_the_save_cursor() {
    let mut session = session();
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("saved.scene.ron");
    session.save_as(&path).unwrap();
    for step in 0..HISTORY_LIMIT {
        rename(&mut session, format!("Edit {step}"));
    }
    for _ in 0..HISTORY_LIMIT {
        assert!(session.undo().unwrap());
    }
    let mut external = session.document().scene().clone();
    external.entities[0].name = "Edit 0".into();
    external.write(&path).unwrap();
    assert!(
        session
            .reload_sources(Some(EditorDocument::open(path).unwrap()), BTreeMap::new())
            .unwrap()
    );
    assert!(!session.is_dirty());
    assert!(session.undo().unwrap());
    assert_eq!(session.document().scene().entities[0].name, "Initial");
    assert!(session.is_dirty());
    assert!(session.redo().unwrap());
    assert_eq!(session.document().scene(), &external);
    assert!(!session.is_dirty());
    for step in 1..HISTORY_LIMIT {
        assert!(session.redo().unwrap());
        assert_eq!(
            session.document().scene().entities[0].name,
            format!("Edit {step}")
        );
        assert!(session.is_dirty());
    }
    assert!(!session.can_redo());
    assert!(!session.redo().unwrap());
    for _ in 1..HISTORY_LIMIT {
        assert!(session.undo().unwrap());
    }
    assert_eq!(session.document().scene(), &external);
    assert!(!session.is_dirty());
}

#[test]
fn variant_only_scene_patch_is_non_empty_and_round_trips_apply() {
    use nara_core::AssetId;
    use nara_scene::authoring::{OverrideBaseline, RawKeyedListPatch, RawRon};
    let base_asset: AssetId = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let mut before = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea746".parse().unwrap());
    let mut v_before = PrefabVariant::new(base_asset);
    v_before
        .overrides
        .insert("game.Stats.hp".into(), RawRon::from_ron("250").unwrap());
    before.variant = Some(v_before);

    let mut after = before.clone();
    let v_after = after.variant.as_mut().unwrap();
    v_after.overrides.clear();
    v_after.override_baselines.insert(
        "game.Stats.hp".into(),
        OverrideBaseline {
            value: Some(RawRon::from_ron("100").unwrap()),
            removed: false,
            schema_version: nara_reflect::ComponentSchemaVersion::ONE,
        },
    );
    v_after
        .keyed_list_patches
        .insert("game.Rack.slots".into(), RawKeyedListPatch::default());

    let patch = ScenePatch::between(&before, &after);
    assert!(!patch.is_empty());
    assert!(!patch.local_rows_only());
    assert_eq!(patch.label(), "Edit Variant Overrides");
    assert!(patch.estimated_bytes() > 0);

    let mut doc = before.clone();
    patch.apply(&mut doc, true);
    assert_eq!(doc, after);
    patch.apply(&mut doc, false);
    assert_eq!(doc, before);
}

#[test]
fn a_p2_7_estimated_bytes_scales_with_keyed_list_patch_and_baseline_ron_payload() {
    use nara_core::AssetId;
    use nara_reflect::InsertAnchor;
    use nara_scene::authoring::{
        OverrideBaseline, PrefabInstance, RawKeyedListInsert, RawKeyedListPatch, RawRon,
    };
    let base_asset: AssetId = "0193a100-1111-7000-8000-000000000011".parse().unwrap();
    let big_ron = format!(
        "(slot_id: \"big\", name: \"{}\", damage: 1)",
        "x".repeat(2048)
    );

    // 1. Variant patch byte accounting scales with actual RON payload length (not flat 128).
    let mut v_before = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea747".parse().unwrap());
    v_before.variant = Some(PrefabVariant::new(base_asset));
    let mut v_after_small = v_before.clone();
    v_after_small
        .variant
        .as_mut()
        .unwrap()
        .keyed_list_patches
        .insert("game.Rack.slots".into(), RawKeyedListPatch::default());
    let mut v_after_big = v_before.clone();
    v_after_big
        .variant
        .as_mut()
        .unwrap()
        .keyed_list_patches
        .insert(
            "game.Rack.slots".into(),
            RawKeyedListPatch {
                insert: vec![RawKeyedListInsert {
                    anchor: InsertAnchor::End,
                    value: RawRon::from_ron(&big_ron).unwrap(),
                }],
                ..Default::default()
            },
        );
    let small_bytes = ScenePatch::between(&v_before, &v_after_small).estimated_bytes();
    let big_bytes = ScenePatch::between(&v_before, &v_after_big).estimated_bytes();
    assert!(
        big_bytes >= small_bytes + 2048,
        "expected variant estimated_bytes to reflect RON payload ({big_bytes} vs {small_bytes})"
    );

    // 2. Instance entity patch byte accounting scales with overrides/baselines/keyed_list_patches.
    let mut s_before = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea748".parse().unwrap());
    let mut mount = SceneEntity::new(
        "11111111-1111-4111-8111-000000000010".parse().unwrap(),
        "Mount",
    );
    mount.prefab = Some(PrefabInstance::new(base_asset));
    s_before.entities.push(mount);
    let mut s_after = s_before.clone();
    let inst = s_after.entities[0].prefab.as_mut().unwrap();
    inst.override_baselines.insert(
        "game.Rack.slots".into(),
        OverrideBaseline {
            value: Some(RawRon::from_ron(&format!("\"{}\"", "y".repeat(1024))).unwrap()),
            removed: false,
            schema_version: nara_reflect::ComponentSchemaVersion::ONE,
        },
    );
    inst.keyed_list_patches.insert(
        "game.Rack.slots".into(),
        RawKeyedListPatch {
            insert: vec![RawKeyedListInsert {
                anchor: InsertAnchor::End,
                value: RawRon::from_ron(&big_ron).unwrap(),
            }],
            ..Default::default()
        },
    );
    let inst_bytes = ScenePatch::between(&s_before, &s_after).estimated_bytes();
    assert!(
        inst_bytes >= 3072,
        "expected instance estimated_bytes to reflect baseline + patch RON ({inst_bytes})"
    );
}

#[test]
fn a_p1_9_rebase_rebinds_override_baselines_on_instance_and_variant() {
    use nara_core::{AssetId, vfs::VfsPath};
    use nara_reflect::{
        AssetReferenceDemand, ComponentCapability, ComponentFieldId, ComponentFieldPath,
        ComponentFieldSchema, ComponentSchema, ComponentSchemaCatalog, ComponentSchemaVersion,
        ComponentTypeId, ComponentValueShape,
    };
    use nara_scene::authoring::{OverrideBaseline, PrefabInstance, RawRon, SceneAssetRecord};

    let icon_comp = ComponentTypeId::new("game.Icon");
    let schema = ComponentSchema::new(icon_comp.clone(), "Icon", ComponentSchemaVersion::ONE)
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_fields([ComponentFieldSchema::optional(
            ComponentFieldId::new("tex"),
            "Texture",
            ComponentFieldPath::from_fields(["tex"]),
            ComponentValueShape::optional(ComponentValueShape::asset_ref(
                AssetReferenceDemand::Immediate,
            )),
        )
        .with_capabilities([
            ComponentCapability::Scene,
            ComponentCapability::Inspect,
            ComponentCapability::Edit,
            ComponentCapability::AssetRef,
        ])]);
    let registry = EditorRegistry::new(
        [],
        ComponentSchemaCatalog::from_components([schema]).unwrap(),
    )
    .unwrap();

    let prefab_asset: AssetId = "0193a100-1111-7000-8000-000000000020".parse().unwrap();
    let tex_a: AssetId = "0193a100-1111-7000-8000-000000000021".parse().unwrap();
    let tex_b: AssetId = "0193a100-1111-7000-8000-000000000022".parse().unwrap();
    let rec_a = SceneAssetRecord {
        id: tex_a,
        hint: VfsPath::new("a.png").unwrap(),
    };
    let rec_b = SceneAssetRecord {
        id: tex_b,
        hint: VfsPath::new("b.png").unwrap(),
    };

    // 1. Instance rebase: external edit collides alias name `"shared"` -> `tex_b`,
    //    so our patch's `"shared"` (`tex_a`) gets rebound to a fresh alias (`"a"`),
    //    AND `override_baselines["game.Icon.tex"]` MUST be re-encoded to `"a"` too!
    let mut base_scene =
        SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea749".parse().unwrap());
    let mut mount = SceneEntity::new(
        "11111111-1111-4111-8111-000000000020".parse().unwrap(),
        "Mount",
    );
    mount.prefab = Some(PrefabInstance::new(prefab_asset));
    base_scene.entities.push(mount);

    let mut local_after = base_scene.clone();
    local_after.assets.insert("shared".into(), rec_a.clone());
    {
        let inst = local_after.entities[0].prefab.as_mut().unwrap();
        inst.overrides.insert(
            "game.Icon.tex".into(),
            RawRon::from_ron("Some(\"@shared\")").unwrap(),
        );
        inst.override_baselines.insert(
            "game.Icon.tex".into(),
            OverrideBaseline {
                value: Some(RawRon::from_ron("Some(\"@shared\")").unwrap()),
                removed: false,
                schema_version: ComponentSchemaVersion::ONE,
            },
        );
    }
    let patch = ScenePatch::between(&base_scene, &local_after);

    let mut external_scene = base_scene.clone();
    external_scene.assets.insert("shared".into(), rec_b.clone());
    let rebased = patch
        .rebased_redo(&external_scene, &registry)
        .expect("instance rebase with colliding alias should succeed");
    let mut merged = external_scene.clone();
    rebased.apply(&mut merged, true);
    let new_alias_a = merged
        .assets
        .iter()
        .find(|(_, rec)| rec.id == tex_a)
        .map(|(name, _)| name.clone())
        .expect("rebound alias for tex_a");
    assert_ne!(new_alias_a, "shared");
    let merged_inst = merged.entities[0].prefab.as_ref().unwrap();
    assert_eq!(
        merged_inst.override_baselines["game.Icon.tex"]
            .value
            .as_ref()
            .unwrap()
            .as_ron(),
        format!("\"@{new_alias_a}\"")
    );

    // 2. Variant rebase: same alias collision on a PrefabVariant document!
    let mut var_base = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea750".parse().unwrap());
    var_base.variant = Some(PrefabVariant::new(prefab_asset));
    let mut var_after = var_base.clone();
    var_after.assets.insert("shared".into(), rec_a.clone());
    {
        let v = var_after.variant.as_mut().unwrap();
        v.overrides.insert(
            "game.Icon.tex".into(),
            RawRon::from_ron("Some(\"@shared\")").unwrap(),
        );
        v.override_baselines.insert(
            "game.Icon.tex".into(),
            OverrideBaseline {
                value: Some(RawRon::from_ron("Some(\"@shared\")").unwrap()),
                removed: false,
                schema_version: ComponentSchemaVersion::ONE,
            },
        );
    }
    let var_patch = ScenePatch::between(&var_base, &var_after);
    let mut var_external = var_base.clone();
    var_external.assets.insert("shared".into(), rec_b);
    let var_rebased = var_patch
        .rebased_redo(&var_external, &registry)
        .expect("variant rebase with colliding alias should succeed");
    let mut var_merged = var_external.clone();
    var_rebased.apply(&mut var_merged, true);
    let new_var_alias_a = var_merged
        .assets
        .iter()
        .find(|(_, rec)| rec.id == tex_a)
        .map(|(name, _)| name.clone())
        .expect("rebound variant alias for tex_a");
    assert_ne!(new_var_alias_a, "shared");
    let merged_var = var_merged.variant.as_ref().unwrap();
    assert_eq!(
        merged_var.override_baselines["game.Icon.tex"]
            .value
            .as_ref()
            .unwrap()
            .as_ron(),
        format!("\"@{new_var_alias_a}\"")
    );
}
