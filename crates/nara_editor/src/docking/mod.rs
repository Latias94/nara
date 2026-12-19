mod layout_file;

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use dockspace::{
    Axis, ClosePolicy, DockDocument, DockLayout, DockNode, DockPolicy, DockRoot, DockSurface,
    Dockspace, ExternalKey, ItemId, ItemKeyMap, RootId, SurfaceId as DockSurfaceId,
    UnknownKeyPolicy,
};
use fret_dockspace::SolvedSurface;
use fret_host::{
    ClientTitlebarConfig, DockHeaderActionVisual, DockTabDecoration, SurfaceId,
    session::{
        DockChromeTheme, DockMetrics, HeaderActionId, HeaderActionSlot, HostSession,
        WindowChromeSlots,
    },
};

pub const DOCK_SURFACE: DockSurfaceId = DockSurfaceId::const_new::<1>();

pub const SCENE: SurfaceId = SurfaceId::ROOT;
pub const HIERARCHY: SurfaceId = SurfaceId(2);
pub const INSPECTOR: SurfaceId = SurfaceId(3);
pub const ASSETS: SurfaceId = SurfaceId(4);
pub const ANIMATION: SurfaceId = SurfaceId(8);
pub const CONSOLE: SurfaceId = SurfaceId(5);

pub const OVERLAY: SurfaceId = SurfaceId(9);
pub const HEADER: SurfaceId = SurfaceId(6);
pub const STATUS_BAR: SurfaceId = SurfaceId(7);

pub(crate) fn chrome_slots() -> WindowChromeSlots {
    WindowChromeSlots::default()
        .with_top(HEADER, 36.)
        .with_bottom(STATUS_BAR, 24.)
        .with_overlay(OVERLAY)
        .with_client_titlebar(ClientTitlebarConfig::default())
}

pub(crate) fn chrome_theme() -> DockChromeTheme {
    use fret_render::Color;
    let mut theme = DockChromeTheme::dark();
    theme.chrome = Color::from_srgb8(23, 26, 31, 255);
    theme.selected = Color::from_srgb8(29, 33, 40, 255);
    theme.hover = Color::from_srgb8(42, 50, 60, 255);
    theme.pressed = Color::from_srgb8(52, 64, 75, 255);
    theme.ink = Color::from_srgb8(230, 234, 240, 255);
    theme.active_tab_ink = Some(Color::from_srgb8(230, 234, 240, 255));
    theme.inactive_tab_ink = Some(Color::from_srgb8(138, 148, 163, 255));
    theme.active_tab_indicator = Some(Color::from_srgb8(94, 200, 191, 255));
    theme.active_tab_indicator_height = 2.0;
    theme.splitter = Some(Color::from_srgb8(37, 43, 52, 255));
    theme.canvas_backdrop = Some(Color::from_srgb8(17, 20, 25, 255));
    theme.group_corner_radius = 6.0;
    theme.group_border = Some(Color::from_srgb8(43, 50, 61, 255));
    theme.group_border_width = 1.0;
    theme.dirty_indicator = Some(Color::from_srgb8(228, 191, 123, 255));
    theme.tab_icon_size = 14.0;
    theme.focus = Color::from_srgb8(120, 224, 213, 255);
    theme
}

pub(crate) fn chrome_metrics() -> DockMetrics {
    let mut metrics = DockMetrics::default();
    metrics.header_height = 34.0;
    metrics
}

pub const ALL_PANES: [(SurfaceId, &str, &str); 6] = [
    (SCENE, "scene", "Scene View"),
    (HIERARCHY, "hierarchy", "Hierarchy"),
    (INSPECTOR, "inspector", "Inspector"),
    (ASSETS, "assets", "Assets"),
    (CONSOLE, "console", "Console"),
    (ANIMATION, "animation", "Animation"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaneItems {
    pub scene: ItemId,
    pub hierarchy: ItemId,
    pub inspector: ItemId,
    pub assets: ItemId,
    pub console: ItemId,
    pub animation: ItemId,
}

impl PaneItems {
    fn from_keys<E>(
        mut lookup: impl FnMut(&str) -> std::result::Result<ItemId, E>,
    ) -> std::result::Result<Self, E> {
        let [scene, hierarchy, inspector, assets, console, animation] =
            ALL_PANES.map(|(_, key, _)| lookup(key));
        Ok(Self {
            scene: scene?,
            hierarchy: hierarchy?,
            inspector: inspector?,
            assets: assets?,
            console: console?,
            animation: animation?,
        })
    }

    pub fn item_for(self, pane: SurfaceId) -> Option<ItemId> {
        match pane {
            SCENE => Some(self.scene),
            HIERARCHY => Some(self.hierarchy),
            INSPECTOR => Some(self.inspector),
            ASSETS => Some(self.assets),
            CONSOLE => Some(self.console),
            ANIMATION => Some(self.animation),
            _ => None,
        }
    }
}

pub fn pane_id_for_key(key: &str) -> Option<SurfaceId> {
    ALL_PANES
        .iter()
        .find_map(|&(id, name, _)| (name == key).then_some(id))
}

pub(crate) fn configure_layout(config: &mut dockspace::LayoutConfig) {
    config.surface_padding = dockspace::EdgeInsets::uniform(6.);
    config.pane_gap = 6.;
    config.splitter_thickness = 1.;
    config.splitter_hit_extent = 8.;
    config.tabs_chrome.header_height = chrome_metrics().header_height;
}

pub(crate) fn tab_decoration(key: &str, dirty: bool) -> DockTabDecoration {
    let key = if key == "animation" { "timeline" } else { key };
    DockTabDecoration::default()
        .with_icon(crate::icons::dock_icon(&format!("nara.{key}")))
        .with_dirty(dirty)
}

pub(crate) fn header_actions(inspector: bool) -> Vec<HeaderActionSlot> {
    let mut slots = Vec::new();
    if inspector {
        slots.push(HeaderActionSlot::new(HeaderActionId::Pin, 28., 2));
    }
    slots.push(HeaderActionSlot::new(HeaderActionId::Float, 28., 1));
    slots
}

pub(crate) fn header_visual(action: HeaderActionId) -> DockHeaderActionVisual {
    let (icon, label) = match action {
        HeaderActionId::Pin => ("nara.pin", "Pin or unpin Inspector selection"),
        HeaderActionId::Float => ("nara.float", "Float or dock panel"),
        _ => return DockHeaderActionVisual::default(),
    };
    DockHeaderActionVisual::default()
        .with_icon(crate::icons::dock_icon(icon))
        .with_label(label)
        .with_tooltip(label)
}

pub fn layout_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".nara").join("editor-layout.json")
}

pub fn load_layout_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    layout_file::read(path)
}

pub fn save_layout_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    layout_file::write(path, bytes)
}

/// Validates a persisted `DockDocument` JSON snapshot against Nara's six editor panes.
pub fn validate_document_json(json: &[u8]) -> Result<(Dockspace, ItemKeyMap, PaneItems)> {
    let text = std::str::from_utf8(json).context("Editor layout is not valid UTF-8")?;
    use dockspace::persistence::{SavedNode, SavedTab};
    let mut document = DockDocument::from_json(text).context("Invalid editor layout JSON")?;
    // Preserve the selected tab, split ratios and floating panes of five-pane saves.
    let contains = |node: &SavedNode, key: &str| match node {
        SavedNode::Pane { item } => item.as_str() == key,
        SavedNode::Tabs { tabs, .. } => tabs
            .iter()
            .any(|tab| matches!(tab,SavedTab::Item(item) if item.as_str()==key)),
        _ => false,
    };
    let animation = ExternalKey::from("animation");
    if !document.hidden_keys.contains(&animation)
        && !document
            .nodes
            .iter()
            .any(|node| contains(node, "animation"))
        && let Some(node) = document.nodes.iter_mut().find(|n| contains(n, "assets"))
    {
        match node {
            SavedNode::Tabs { tabs, .. } => tabs.push(SavedTab::Item(animation)),
            SavedNode::Pane { item } => {
                *node = SavedNode::Tabs {
                    tabs: vec![SavedTab::Item(item.clone()), SavedTab::Item(animation)],
                    selected: 0,
                    central: false,
                }
            }
            _ => {}
        }
    }
    let mut keys = ItemKeyMap::new();
    let (layout, report) =
        document.into_layout_with_policy(&mut keys, UnknownKeyPolicy::KeepVisible, |key| {
            pane_id_for_key(key.as_str()).is_some()
        })?;
    if !report.unknown_keys.is_empty() {
        anyhow::bail!(
            "Editor layout contains unknown pane keys: {:?}",
            report.unknown_keys
        );
    }
    let items = PaneItems::from_keys(|key| {
        keys.id_of(&ExternalKey::from(key))
            .ok_or_else(|| anyhow::anyhow!("Editor layout is missing required pane '{key}'"))
    })?;
    let dock = Dockspace::from_layout(layout, workspace_policy())?;
    Ok((dock, keys, items))
}

pub(crate) fn workspace_policy() -> DockPolicy {
    DockPolicy {
        allow_contained_floating: true,
        allow_multiview: true,
        auto_hide_single_floating_tab_bar: false,
        close: ClosePolicy::Confirm,
        ..DockPolicy::default()
    }
}

/// Installs either a restored `.nara/editor-layout.json` workspace or the default 3-column DCC layout.
pub fn install_workspace(
    host: &mut HostSession,
    saved_layout: Option<&[u8]>,
) -> Result<(PaneItems, Option<String>)> {
    let workspace = load_workspace(host, saved_layout)?;
    host.set_window_chrome_slots(chrome_slots())?;
    host.set_dock_chrome(Some(chrome_theme()), chrome_metrics())?;
    let mut config = host
        .dock_layout_config()
        .context("Missing workspace")?
        .clone();
    configure_layout(&mut config);
    host.set_dock_layout_config(config)?;
    for (pane, key, _) in ALL_PANES {
        // The session owns decorations once run starts. Reserve a stable scene slot
        // and sample its ink from HostApp::dock_chrome_theme on each frame.
        host.set_dock_tab_decoration(pane, tab_decoration(key, pane == SCENE))?;
    }
    for action in [HeaderActionId::Pin, HeaderActionId::Float] {
        host.set_dock_header_action_visual(action, header_visual(action));
    }
    for pane in [CONSOLE, INSPECTOR] {
        if let Some(node) = host.dock_tabs_node(pane) {
            host.set_dock_header_actions(node, &[], &header_actions(pane == INSPECTOR))?;
        }
    }
    Ok(workspace)
}

fn load_workspace(
    host: &mut HostSession,
    saved_layout: Option<&[u8]>,
) -> Result<(PaneItems, Option<String>)> {
    if let Some(bytes) = saved_layout {
        match validate_document_json(bytes).and_then(|(dock, keys, items)| {
            let restored = dock.save_document(&keys, None)?.to_json_bytes()?;
            host.restore_dockspace_document(&restored, pane_id_for_key)
                .map_err(|error| anyhow::anyhow!("Could not restore dockspace layout: {error}"))?;
            Ok(items)
        }) {
            Ok(items) => return Ok((items, None)),
            Err(error) => {
                let items = install_default_layout(host)?;
                return Ok((
                    items,
                    Some(format!(
                        "Reset editor layout to defaults because saved layout was rejected: {error:#}"
                    )),
                ));
            }
        }
    }
    Ok((install_default_layout(host)?, None))
}

pub fn install_default_layout(host: &mut HostSession) -> Result<PaneItems> {
    let (layout, keys, items) = default_layout()?;
    host.set_dockspace_document(
        layout,
        keys,
        [
            (items.scene, SCENE),
            (items.hierarchy, HIERARCHY),
            (items.inspector, INSPECTOR),
            (items.assets, ASSETS),
            (items.console, CONSOLE),
            (items.animation, ANIMATION),
        ],
    )?;
    Ok(items)
}

pub(crate) fn default_layout() -> Result<(DockLayout, ItemKeyMap, PaneItems)> {
    let mut keys = ItemKeyMap::new();
    let items = PaneItems::from_keys(|key| Ok::<_, anyhow::Error>(keys.ensure_item(key)))?;
    let upper = DockNode::split(
        Axis::Horizontal,
        [
            (DockNode::tabs([items.hierarchy]), 0.22),
            (DockNode::central_tabs([items.scene]), 0.78),
        ],
    )?;
    let workspace = DockNode::split(
        Axis::Vertical,
        [
            (upper, 0.72),
            (
                DockNode::tabs([items.assets, items.console, items.animation]),
                0.28,
            ),
        ],
    )?;
    let root_node = DockNode::split(
        Axis::Horizontal,
        [(workspace, 0.76), (DockNode::tabs([items.inspector]), 0.24)],
    )?;
    let layout = DockLayout::new([DockSurface::new(
        DOCK_SURFACE,
        DockRoot::new(RootId::const_new::<1>(), root_node),
    )])?;
    Ok((layout, keys, items))
}

/// Returns whether a pane item is currently floating (either in a contained floating frame
/// on the primary surface or torn out into its own native peer window).
pub fn is_pane_floating(surface: &SolvedSurface, item: ItemId) -> bool {
    // Inactive tabs (notably Console next to Assets) have no active pane placement.
    if let Some(group) = surface
        .layout()
        .all_tabs()
        .find(|tabs| tabs.members.iter().any(|m| m.item == Some(item)))
    {
        return group.is_floating;
    }
    let Some(pane) = surface.layout().all_panes().find(|pane| pane.item == item) else {
        // Absent from primary window's solved panes means torn out to a peer native window (or hidden).
        return true;
    };
    surface
        .layout()
        .contained
        .iter()
        .any(|frame| frame.root == pane.root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assets_span_both_upper_panes_beside_full_height_inspector() {
        let (layout, _, items) = default_layout().unwrap();
        let mut dock = Dockspace::from_layout(layout, workspace_policy()).unwrap();
        configure_layout(dock.config_mut());
        let solved = dock
            .solve(
                DOCK_SURFACE,
                dockspace::LogicalRect::new(0., 36., 1440., 840.).unwrap(),
                dockspace::LayoutDirection::Ltr,
                &fret_dockspace::StaticMetrics::default(),
            )
            .unwrap();
        let bounds = |item| {
            solved
                .all_tabs()
                .find(|group| group.members.iter().any(|member| member.item == Some(item)))
                .unwrap()
                .bounds
        };
        let (left, center, bottom, right) = (
            bounds(items.hierarchy),
            bounds(items.scene),
            bounds(items.assets),
            bounds(items.inspector),
        );
        assert_eq!(bottom, bounds(items.console));
        assert_eq!(bottom, bounds(items.animation));
        let near = |a: f64, b: f64| assert!((a - b).abs() < 0.01, "{a} vs {b}");
        near(left.x(), 6.);
        near(left.x(), bottom.x());
        near(left.x() + left.width() + 6., center.x());
        near(center.x() + center.width(), bottom.x() + bottom.width());
        near(bottom.y(), center.y() + center.height() + 6.);
        near(right.x(), bottom.x() + bottom.width() + 6.);
        near(right.height(), 828.);
    }

    #[test]
    fn previous_three_column_layout_round_trips_through_dock_document_json() {
        let mut keys = ItemKeyMap::new();
        let items = PaneItems::from_keys(|key| Ok::<_, anyhow::Error>(keys.ensure_item(key)))
            .expect("pane items");
        let center = DockNode::split(
            Axis::Vertical,
            [
                (DockNode::central_tabs([items.scene]), 0.72),
                (DockNode::tabs([items.assets, items.console]), 0.28),
            ],
        )
        .unwrap();
        let root_node = DockNode::split(
            Axis::Horizontal,
            [
                (DockNode::tabs([items.hierarchy]), 0.20),
                (center, 0.54),
                (DockNode::tabs([items.inspector]), 0.26),
            ],
        )
        .unwrap();
        let layout = DockLayout::new([DockSurface::new(
            DOCK_SURFACE,
            DockRoot::new(RootId::const_new::<1>(), root_node),
        )])
        .unwrap();
        let policy = DockPolicy {
            allow_contained_floating: true,
            allow_multiview: true,
            close: ClosePolicy::Confirm,
            ..DockPolicy::default()
        };
        let dock = Dockspace::from_layout(layout, policy).unwrap();
        let json = dock
            .save_document(&keys, None)
            .unwrap()
            .to_json_pretty()
            .unwrap();
        let (restored, _, restored_items) = validate_document_json(json.as_bytes()).unwrap();
        assert_eq!(restored.all_items().len(), ALL_PANES.len());
        assert!(restored.item_location(restored_items.inspector).is_some());
        assert_eq!(
            restored
                .item_location(restored_items.animation)
                .unwrap()
                .node,
            restored.item_location(restored_items.assets).unwrap().node
        );
    }

    #[test]
    fn layout_file_round_trips_atomically_inside_project_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = layout_path(dir.path());
        assert!(load_layout_bytes(&path).unwrap().is_none());
        save_layout_bytes(&path, br#"{"version":1}"#).unwrap();
        assert_eq!(
            load_layout_bytes(&path).unwrap().as_deref(),
            Some(b"{\"version\":1}".as_slice())
        );
    }
}
