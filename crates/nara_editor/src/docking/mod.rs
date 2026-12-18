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
    SurfaceId,
    session::{DockChromeTheme, DockMetrics, HostSession, WindowChromeSlots},
};

pub const DOCK_SURFACE: DockSurfaceId = DockSurfaceId::const_new::<1>();

pub const SCENE: SurfaceId = SurfaceId::ROOT;
pub const HIERARCHY: SurfaceId = SurfaceId(2);
pub const INSPECTOR: SurfaceId = SurfaceId(3);
pub const ASSETS: SurfaceId = SurfaceId(4);
pub const CONSOLE: SurfaceId = SurfaceId(5);

pub const HEADER: SurfaceId = SurfaceId(6);
pub const STATUS_BAR: SurfaceId = SurfaceId(7);

pub(crate) fn chrome_slots() -> WindowChromeSlots {
    WindowChromeSlots::default()
        .with_top(HEADER, 36.)
        .with_bottom(STATUS_BAR, 24.)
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
    theme.splitter = Some(Color::from_srgb8(48, 55, 65, 255));
    theme.focus = Color::from_srgb8(120, 224, 213, 255);
    theme
}

pub(crate) fn chrome_metrics() -> DockMetrics {
    let mut metrics = DockMetrics::default();
    metrics.header_height = 34.0;
    metrics
}

pub const ALL_PANES: [(SurfaceId, &str, &str); 5] = [
    (SCENE, "scene", "Scene View"),
    (HIERARCHY, "hierarchy", "Hierarchy"),
    (INSPECTOR, "inspector", "Inspector"),
    (ASSETS, "assets", "Assets"),
    (CONSOLE, "console", "Console"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaneItems {
    pub scene: ItemId,
    pub hierarchy: ItemId,
    pub inspector: ItemId,
    pub assets: ItemId,
    pub console: ItemId,
}

impl PaneItems {
    fn from_keys<E>(
        mut lookup: impl FnMut(&str) -> std::result::Result<ItemId, E>,
    ) -> std::result::Result<Self, E> {
        let [scene, hierarchy, inspector, assets, console] =
            ALL_PANES.map(|(_, key, _)| lookup(key));
        Ok(Self {
            scene: scene?,
            hierarchy: hierarchy?,
            inspector: inspector?,
            assets: assets?,
            console: console?,
        })
    }

    pub fn item_for(self, pane: SurfaceId) -> Option<ItemId> {
        match pane {
            SCENE => Some(self.scene),
            HIERARCHY => Some(self.hierarchy),
            INSPECTOR => Some(self.inspector),
            ASSETS => Some(self.assets),
            CONSOLE => Some(self.console),
            _ => None,
        }
    }
}

pub fn pane_id_for_key(key: &str) -> Option<SurfaceId> {
    ALL_PANES
        .iter()
        .find_map(|&(id, name, _)| (name == key).then_some(id))
}

pub fn pane_title(id: SurfaceId, dirty: bool) -> Option<&'static str> {
    if id == SCENE && dirty {
        return Some("Scene View *");
    }
    ALL_PANES
        .iter()
        .find_map(|&(pane, _, title)| (pane == id).then_some(title))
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

/// Validates a persisted `DockDocument` JSON snapshot against Nara's five editor panes.
pub fn validate_document_json(json: &[u8]) -> Result<(Dockspace, ItemKeyMap, PaneItems)> {
    let text = std::str::from_utf8(json).context("Editor layout is not valid UTF-8")?;
    let document = DockDocument::from_json(text).context("Invalid editor layout JSON")?;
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
    let policy = DockPolicy {
        allow_contained_floating: true,
        allow_multiview: true,
        auto_hide_single_floating_tab_bar: false,
        close: ClosePolicy::Confirm,
        ..DockPolicy::default()
    };
    let dock = Dockspace::from_layout(layout, policy)?;
    Ok((dock, keys, items))
}

/// Installs either a restored `.nara/editor-layout.json` workspace or the default 3-column DCC layout.
pub fn install_workspace(
    host: &mut HostSession,
    saved_layout: Option<&[u8]>,
) -> Result<(PaneItems, Option<String>)> {
    let workspace = load_workspace(host, saved_layout)?;
    host.set_window_chrome_slots(chrome_slots())?;
    host.set_dock_chrome(Some(chrome_theme()), chrome_metrics())?;
    Ok(workspace)
}

fn load_workspace(
    host: &mut HostSession,
    saved_layout: Option<&[u8]>,
) -> Result<(PaneItems, Option<String>)> {
    if let Some(bytes) = saved_layout {
        match validate_document_json(bytes).and_then(|(_, _, items)| {
            host.restore_dockspace_document(bytes, pane_id_for_key)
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
        ],
    )?;
    Ok(items)
}

pub(crate) fn default_layout() -> Result<(DockLayout, ItemKeyMap, PaneItems)> {
    let mut keys = ItemKeyMap::new();
    let items = PaneItems::from_keys(|key| Ok::<_, anyhow::Error>(keys.ensure_item(key)))?;
    let center = DockNode::split(
        Axis::Vertical,
        [
            // Leave room for a full preview card and its caption at 1280 × 800.
            (DockNode::central_tabs([items.scene]), 0.69),
            (DockNode::tabs([items.assets, items.console]), 0.31),
        ],
    )?;
    let root_node = DockNode::split(
        Axis::Horizontal,
        [
            (DockNode::tabs([items.hierarchy]), 0.20),
            (center, 0.54),
            (DockNode::tabs([items.inspector]), 0.26),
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
    fn default_layout_round_trips_through_dock_document_json() {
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
        assert_eq!(restored.all_items().len(), 5);
        assert!(restored.item_location(restored_items.inspector).is_some());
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
