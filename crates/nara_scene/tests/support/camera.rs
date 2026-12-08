pub(crate) const SCENE: &str = r#"
Scene(
    version: 1,
    id: "681a78dc-b6ab-4f3a-8eb6-4742d2ced237",
    entities: [
        (
            id: "4f99b200-2a5e-4872-8d3d-000000000001",
            name: "Default Camera",
            components: {"nara.Camera2dSource": ()},
        ),
        (
            id: "4f99b200-2a5e-4872-8d3d-000000000002",
            name: "Alternate Camera",
            components: {
                "nara.Camera2dSource": (
                    viewport_height: 180.0,
                    clear_color: (0.25, 0.5, 0.75, 1.0),
                    order: -2,
                    active: false,
                ),
            },
        ),
    ],
)"#;
