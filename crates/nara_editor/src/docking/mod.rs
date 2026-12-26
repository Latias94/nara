mod layout_file;
mod store;
use std::collections::HashMap;
pub use store::*;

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

pub(crate) const HEADER_HEIGHT: f32 = 36.;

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
        .with_top(HEADER, HEADER_HEIGHT)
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

pub type DockBindings = HashMap<SurfaceId, ItemId>;

fn builtin_items<E>(
    mut lookup: impl FnMut(&str) -> std::result::Result<ItemId, E>,
) -> std::result::Result<DockBindings, E> {
    builtin_factories()
        .map(|factory| Ok((factory.reserved.expect("builtin"), lookup(factory.key())?)))
        .collect()
}

pub fn pane_id_for_key(key: &str) -> Option<SurfaceId> {
    builtin_factories()
        .find(|factory| factory.key() == key)?
        .reserved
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
    nara_core::ProjectWorkspaceLayout::new(project_dir).editor_layout()
}

pub fn load_layout_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    layout_file::read(path)
}

pub fn save_layout_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    layout_file::write(path, bytes)
}

/// Check required built-ins and retain well-formed missing extension instances.
pub fn validate_document_json(json: &[u8]) -> Result<(Dockspace, ItemKeyMap, DockBindings)> {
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
            SavedNode::Tabs {
                tabs,
                selected,
                pinned_count,
                ..
            } => {
                let pinned = tabs
                    .get(..*pinned_count)
                    .context("Invalid pinned tab count")?;
                if pinned
                    .iter()
                    .any(|tab| matches!(tab, SavedTab::Item(item) if item.as_str() == "assets"))
                {
                    // Keep the unpinned suffix and its active tab intact.
                    tabs.insert(*pinned_count, SavedTab::Item(animation));
                    if *selected >= *pinned_count {
                        *selected = selected.checked_add(1).context("Invalid tab selection")?;
                    }
                    *pinned_count += 1;
                } else {
                    tabs.push(SavedTab::Item(animation));
                }
            }
            SavedNode::Pane { item } => {
                *node = SavedNode::Tabs {
                    tabs: vec![SavedTab::Item(item.clone()), SavedTab::Item(animation)],
                    selected: 0,
                    central: false,
                    pinned_count: 0,
                }
            }
            _ => {}
        }
    }
    let mut keys = ItemKeyMap::new();
    let (layout, _) =
        document.into_layout_with_policy(&mut keys, UnknownKeyPolicy::KeepVisible, |key| {
            pane_id_for_key(key.as_str()).is_some()
        })?;
    for (_, key) in keys.iter() {
        PanelInstanceKey::parse(key.as_str())?;
    }
    let items = builtin_items(|key| {
        keys.id_of(&ExternalKey::from(key))
            .ok_or_else(|| anyhow::anyhow!("Editor layout is missing required pane '{key}'"))
    })?;
    let mut dock = Dockspace::from_layout(layout, workspace_policy())?;
    // fret-host does not expose a runtime tab-pinning HostCommand, so enforce built-in
    // tab pinning during layout load/migration (while keeping ClosePolicy::Confirm so
    // shutdown checks succeed) and preserve each group's existing tab order.
    let builtins: std::collections::HashSet<ItemId> = items.values().copied().collect();
    let mut visited_tabs = std::collections::HashSet::new();
    for &item in items.values() {
        if let Some(location) = dock.item_location(item)
            && visited_tabs.insert(location.node)
            && let Some(members) = dock.tabs_members(location.node)
        {
            for member in members {
                if !member.pinned
                    && member
                        .item
                        .is_some_and(|member_item| builtins.contains(&member_item))
                {
                    dock.pin_tab(location.node, member.key)?;
                }
            }
        }
    }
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

/// Installs either a restored `.nara/local/editor-layout.json` workspace or the default 3-column DCC layout.
pub fn install_workspace(
    host: &mut HostSession,
    saved_layout: Option<&[u8]>,
    app: &mut crate::app::EditorApp,
) -> Result<Option<String>> {
    let mut warning = None;
    let restored = saved_layout.and_then(|bytes| match validate_document_json(bytes) {
        Ok((dock, keys, items)) => Some((dock.to_layout(), keys, items)),
        Err(error) => {
            warning = Some(format!(
                "Reset editor layout to defaults because saved layout was rejected: {error:#}"
            ));
            None
        }
    });
    let (layout, mut keys, mut items) = match restored {
        Some(restored) => restored,
        None => default_layout()?,
    };
    let mut dock = Dockspace::from_layout(layout, workspace_policy())?;
    app.mount_dynamic(host, &mut dock, &mut keys, &mut items)?;
    host.set_dockspace_document(
        dock.to_layout(),
        keys,
        items.iter().map(|(&surface, &item)| (item, surface)),
    )?;
    app.dock_items = Some(items);
    host.set_window_chrome_slots(chrome_slots())?;
    host.set_dock_chrome(Some(chrome_theme()), chrome_metrics())?;
    let mut config = host
        .dock_layout_config()
        .context("Missing workspace")?
        .clone();
    configure_layout(&mut config);
    host.set_dock_layout_config(config)?;
    for factory in builtin_factories() {
        let pane = factory.reserved.expect("builtin");
        let key = factory.key();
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
    Ok(warning)
}

pub(crate) fn default_layout() -> Result<(DockLayout, ItemKeyMap, DockBindings)> {
    let mut keys = ItemKeyMap::new();
    let items = builtin_items(|key| Ok::<_, anyhow::Error>(keys.ensure_item(key)))?;
    let upper = DockNode::split(
        Axis::Horizontal,
        [
            (
                DockNode::tabs([items[&HIERARCHY]]).with_pinned_count(1),
                0.22,
            ),
            (
                DockNode::central_tabs([items[&SCENE]]).with_pinned_count(1),
                0.78,
            ),
        ],
    )?;
    let workspace = DockNode::split(
        Axis::Vertical,
        [
            (upper, 0.72),
            (
                DockNode::tabs([items[&ASSETS], items[&CONSOLE], items[&ANIMATION]])
                    .with_pinned_count(3),
                0.28,
            ),
        ],
    )?;
    let root_node = DockNode::split(
        Axis::Horizontal,
        [
            (workspace, 0.76),
            (
                DockNode::tabs([items[&INSPECTOR]]).with_pinned_count(1),
                0.24,
            ),
        ],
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
            bounds(items[&HIERARCHY]),
            bounds(items[&SCENE]),
            bounds(items[&ASSETS]),
            bounds(items[&INSPECTOR]),
        );
        assert_eq!(bottom, bounds(items[&CONSOLE]));
        assert_eq!(bottom, bounds(items[&ANIMATION]));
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
    fn upgrading_five_panes_preserves_the_pinned_prefix_and_active_console() {
        use dockspace::{TabKey, persistence::SavedNode};
        let (layout, keys, _) = default_layout().unwrap();
        let dock = Dockspace::from_layout(layout, workspace_policy()).unwrap();
        for count in 0..=2 {
            let mut document = dock.save_document(&keys, None).unwrap();
            for node in &mut document.nodes {
                if let SavedNode::Tabs {
                    tabs,
                    pinned_count,
                    selected,
                    ..
                } = node
                    && tabs.len() == 3
                {
                    tabs.pop();
                    *pinned_count = count;
                    *selected = 1;
                }
            }
            let json = document.to_json().unwrap();
            let (dock, keys, items) = validate_document_json(json.as_bytes()).unwrap();
            let group = dock.item_location(items[&ASSETS]).unwrap().node;
            assert_eq!(dock.pinned_tab_count(group), 3);
            assert_eq!(
                dock.selected_tab(group),
                Some(TabKey::Item(items[&CONSOLE]))
            );
            for pane in [ASSETS, CONSOLE, ANIMATION] {
                assert!(dock.is_tab_pinned(group, TabKey::Item(items[&pane])));
                assert!(!dock.can_close_tab(group, TabKey::Item(items[&pane])));
            }
            let saved = dock.save_document(&keys, None).unwrap().to_json().unwrap();
            let (again, keys, _) = validate_document_json(saved.as_bytes()).unwrap();
            assert_eq!(
                again.save_document(&keys, None).unwrap().to_json().unwrap(),
                saved
            );
        }
    }

    #[test]
    fn legacy_unpinned_six_pane_layout_migrates_builtins_to_pinned_while_extensions_stay_closable()
    {
        use dockspace::{TabKey, persistence::SavedNode, persistence::SavedTab};
        let (layout, mut keys, _) = default_layout().unwrap();
        let dock = Dockspace::from_layout(layout, workspace_policy()).unwrap();
        let mut document = dock.save_document(&keys, None).unwrap();
        let ext_key = ExternalKey::new("ext/demo/tool/main");
        for node in &mut document.nodes {
            if let SavedNode::Tabs {
                tabs,
                pinned_count,
                selected,
                ..
            } = node
            {
                *pinned_count = 0;
                if tabs.len() == 3 {
                    // Place an extension tab in front to ensure built-ins move into the pinned
                    // prefix in their original relative order while the extension remains unpinned.
                    tabs.insert(0, SavedTab::Item(ext_key.clone()));
                    *selected = 2; // CONSOLE
                }
            }
        }
        // Also strip "pinned_count" from JSON to simulate pre-pinning saved files.
        let legacy_json = document
            .to_json()
            .unwrap()
            .replace(",\"pinned_count\":0", "")
            .replace("\"pinned_count\":0,", "");
        assert!(!legacy_json.contains("pinned_count"));
        let (migrated, restored_keys, items) =
            validate_document_json(legacy_json.as_bytes()).unwrap();
        for (&surface, &item) in &items {
            let group = migrated.item_location(item).unwrap().node;
            assert!(
                migrated.is_tab_pinned(group, TabKey::Item(item)),
                "built-in {surface:?} should be pinned after migration"
            );
            assert!(
                !migrated.can_close_tab(group, TabKey::Item(item)),
                "built-in {surface:?} should not be interactively closable"
            );
        }
        let bottom = migrated.item_location(items[&ASSETS]).unwrap().node;
        assert_eq!(migrated.pinned_tab_count(bottom), 3);
        assert_eq!(
            migrated.selected_tab(bottom),
            Some(TabKey::Item(items[&CONSOLE]))
        );
        let members = migrated.tabs_members(bottom).unwrap();
        let ext_item = restored_keys.id_of(&ext_key).unwrap();
        let order: Vec<_> = members.iter().filter_map(|m| m.item).collect();
        assert_eq!(
            order,
            vec![items[&ASSETS], items[&CONSOLE], items[&ANIMATION], ext_item]
        );
        assert!(!migrated.is_tab_pinned(bottom, TabKey::Item(ext_item)));
        assert!(migrated.can_close_tab(bottom, TabKey::Item(ext_item)));
        // Round-trip save and reload preserves all pinned counts.
        let saved = migrated
            .save_document(&restored_keys, None)
            .unwrap()
            .to_json()
            .unwrap();
        let (reloaded, reloaded_keys, _) = validate_document_json(saved.as_bytes()).unwrap();
        assert_eq!(
            reloaded
                .save_document(&reloaded_keys, None)
                .unwrap()
                .to_json()
                .unwrap(),
            saved
        );
        let _ = keys.ensure_item("ext/demo/tool/main");
    }

    #[test]
    fn previous_three_column_layout_round_trips_through_dock_document_json() {
        let mut keys = ItemKeyMap::new();
        let items =
            builtin_items(|key| Ok::<_, anyhow::Error>(keys.ensure_item(key))).expect("pane items");
        let center = DockNode::split(
            Axis::Vertical,
            [
                (DockNode::central_tabs([items[&SCENE]]), 0.72),
                (DockNode::tabs([items[&ASSETS], items[&CONSOLE]]), 0.28),
            ],
        )
        .unwrap();
        let root_node = DockNode::split(
            Axis::Horizontal,
            [
                (DockNode::tabs([items[&HIERARCHY]]), 0.20),
                (center, 0.54),
                (DockNode::tabs([items[&INSPECTOR]]), 0.26),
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
        assert_eq!(restored.all_items().len(), builtin_factories().len());
        assert!(restored.item_location(restored_items[&INSPECTOR]).is_some());
        for &item in restored_items.values() {
            let group = restored.item_location(item).unwrap().node;
            assert!(restored.is_tab_pinned(group, dockspace::TabKey::Item(item)));
        }
        assert_eq!(
            restored
                .item_location(restored_items[&ANIMATION])
                .unwrap()
                .node,
            restored
                .item_location(restored_items[&ASSETS])
                .unwrap()
                .node
        );
    }

    #[test]
    fn layout_file_round_trips_atomically_inside_project_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = layout_path(dir.path());
        assert_eq!(
            path,
            nara_core::ProjectWorkspaceLayout::new(dir.path()).editor_layout()
        );
        assert!(load_layout_bytes(&path).unwrap().is_none());
        save_layout_bytes(&path, br#"{"version":1}"#).unwrap();
        assert!(path.is_file());
        assert_eq!(
            load_layout_bytes(&path).unwrap().as_deref(),
            Some(b"{\"version\":1}".as_slice())
        );
    }
}
