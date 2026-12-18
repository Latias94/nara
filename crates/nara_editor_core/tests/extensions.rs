use nara_editor_core::{
    EditorAssetAction, EditorExtensionBundle, EditorExtensionError, EditorExtensionId,
    EditorMenuExtension, EditorPanelDescriptor, EditorPanelDock, EditorRegistry,
    EditorValidationCommand,
};

fn id(name: &str) -> EditorExtensionId {
    EditorExtensionId::new(format!("mygame.tools.{name}")).unwrap()
}

fn menu(name: &str) -> EditorMenuExtension {
    EditorMenuExtension {
        id: id(name),
        menu_path: "Tools".into(),
        label: name.into(),
        shortcut: None,
        command_id: id("validate-drops"),
    }
}

#[test]
fn ids_validate_on_construction_and_deserialization() {
    for invalid in [
        "", " ", "single", ".a", "a.", "a..b", "a.b c", "a.é", "a.b/c",
    ] {
        assert!(matches!(
            EditorExtensionId::new(invalid),
            Err(EditorExtensionError::InvalidId(_))
        ));
        assert!(ron::from_str::<EditorExtensionId>(&format!("{invalid:?}")).is_err());
    }
    let key = id("validate-drops");
    let encoded = ron::to_string(&key).unwrap();
    assert_eq!(ron::from_str::<EditorExtensionId>(&encoded).unwrap(), key);
}

#[test]
fn descriptors_share_one_sorted_namespace_and_bundle_failure_is_atomic() {
    let mut registry = EditorRegistry::default();
    registry.register_menu_item(menu("z")).unwrap();
    registry.register_menu_item(menu("a")).unwrap();
    let panel = EditorPanelDescriptor {
        id: id("panel"),
        title: "Loot".into(),
        blueprint_asset: Some("ui/loot.fretb".into()),
        default_dock: EditorPanelDock::Right,
    };
    registry.register_panel(panel.clone()).unwrap();
    registry
        .register_validation_command(EditorValidationCommand {
            id: id("check"),
            label: "Check".into(),
            description: "Validate loot tables".into(),
            command_id: id("validate-drops"),
        })
        .unwrap();
    let result = registry.register_extensions(EditorExtensionBundle {
        menu_items: vec![menu("b"), menu("panel")],
        ..Default::default()
    });
    assert_eq!(result, Err(EditorExtensionError::DuplicateId(id("panel"))));
    assert_eq!(registry.panels().next(), Some(&panel));
    assert_eq!(
        registry.validation_commands().next().unwrap().id,
        id("check")
    );
    assert_eq!(
        registry.menu_items().cloned().collect::<Vec<_>>(),
        [menu("a"), menu("z")]
    );
}

#[test]
fn asset_actions_match_exact_extensions_and_wildcards_in_id_order() {
    let mut registry = EditorRegistry::default();
    for (name, extensions) in [("image", vec![".png".into()]), ("all", vec![])] {
        registry
            .register_asset_action(EditorAssetAction {
                id: id(name),
                label: name.into(),
                extensions,
                command_id: id("inspect"),
            })
            .unwrap();
    }
    let labels = |extension: &str| {
        registry
            .asset_actions_for(extension)
            .map(|a| a.label.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(labels("PNG"), ["all", "image"]);
    assert_eq!(labels(".png"), ["all", "image"]);
    assert_eq!(labels("apng"), ["all"]);
}
