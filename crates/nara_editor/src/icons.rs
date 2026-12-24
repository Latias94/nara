use fret_data::DataStore;
use fret_render::Icon;

const ICONS: &[(&str, &[u8])] = &[
    (
        "nara.brand",
        include_bytes!("../assets/icons/nara-icon.svg"),
    ),
    ("nara.eye", include_bytes!("../assets/icons/eye.svg")),
    (
        "nara.eye_off",
        include_bytes!("../assets/icons/eye_off.svg"),
    ),
    ("nara.lock", include_bytes!("../assets/icons/lock.svg")),
    ("nara.unlock", include_bytes!("../assets/icons/unlock.svg")),
    ("nara.link", include_bytes!("../assets/icons/link.svg")),
    (
        "nara.timeline",
        include_bytes!("../assets/icons/timeline.svg"),
    ),
    (
        "nara.grid_view",
        include_bytes!("../assets/icons/grid_view.svg"),
    ),
    (
        "nara.list_view",
        include_bytes!("../assets/icons/list_view.svg"),
    ),
    ("nara.select", include_bytes!("../assets/icons/select.svg")),
    ("nara.move", include_bytes!("../assets/icons/move.svg")),
    ("nara.rotate", include_bytes!("../assets/icons/rotate.svg")),
    ("nara.scale", include_bytes!("../assets/icons/scale.svg")),
    ("nara.brush", include_bytes!("../assets/icons/brush.svg")),
    ("nara.frame", include_bytes!("../assets/icons/frame.svg")),
    (
        "nara.hierarchy",
        include_bytes!("../assets/icons/hierarchy.svg"),
    ),
    ("nara.scene", include_bytes!("../assets/icons/scene.svg")),
    (
        "nara.inspector",
        include_bytes!("../assets/icons/inspector.svg"),
    ),
    ("nara.assets", include_bytes!("../assets/icons/assets.svg")),
    (
        "nara.console",
        include_bytes!("../assets/icons/console.svg"),
    ),
    ("nara.grid", include_bytes!("../assets/icons/grid.svg")),
    (
        "nara.colliders",
        include_bytes!("../assets/icons/colliders.svg"),
    ),
    (
        "nara.window_min",
        include_bytes!("../assets/icons/window_min.svg"),
    ),
    (
        "nara.window_max",
        include_bytes!("../assets/icons/window_max.svg"),
    ),
    (
        "nara.window_close",
        include_bytes!("../assets/icons/window_close.svg"),
    ),
    ("nara.pin", include_bytes!("../assets/icons/pin.svg")),
    ("nara.float", include_bytes!("../assets/icons/float.svg")),
    ("nara.save", include_bytes!("../assets/icons/save.svg")),
];

pub(crate) fn publish(store: &mut DataStore) -> anyhow::Result<()> {
    const KIT: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/editor_icons.rs"));
    // All panes share immutable geometry and the renderer's mask IDs.
    static DECODED: std::sync::LazyLock<anyhow::Result<Vec<(&str, Icon)>>> =
        std::sync::LazyLock::new(|| {
            ICONS
                .iter()
                .chain(KIT)
                .map(|&(name, svg)| {
                    let icon = Icon::from_svg_bytes(svg)
                        .ok_or_else(|| anyhow::anyhow!("invalid editor icon {name}"))?;
                    Ok((name, icon))
                })
                .collect()
        });
    for (name, icon) in DECODED
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))?
    {
        store.publish_icon(name, icon.clone())?;
    }
    Ok(())
}

pub(crate) fn dock_icon(name: &str) -> Option<Icon> {
    let (_, svg) = ICONS.iter().find(|(key, _)| *key == name)?;
    Icon::from_svg_bytes(svg)
}
