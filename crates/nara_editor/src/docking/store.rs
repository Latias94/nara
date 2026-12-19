use std::collections::HashMap;

use super::*;
use fret_data::patch::MountedBlueprint;
use nara_core::EntityUuid;
use nara_editor_core::{EditorExtensionId, ExtensionHost};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PanelTypeId(String);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PanelInstanceKey(String);

pub(crate) const LOCKED: &str = "inspector/locked/current";

impl PanelInstanceKey {
    pub fn parse(key: &str) -> Result<Self> {
        if pane_id_for_key(key).is_none() && key != LOCKED {
            if let Some(id) = key.strip_prefix("inspector/locked/") {
                id.parse::<EntityUuid>()?;
            } else {
                let mut parts = key.split('/');
                let (Some("ext"), Some(owner), Some(panel), Some(instance), None) = (
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                ) else {
                    anyhow::bail!("Unknown panel key {key:?}");
                };
                EditorExtensionId::new(format!("{owner}.{panel}.{instance}"))?;
            }
        }
        Ok(Self(key.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn type_id(&self) -> PanelTypeId {
        if self.0.starts_with("inspector/locked/") {
            PanelTypeId("inspector".into())
        } else {
            PanelTypeId(
                self.0
                    .rsplit_once('/')
                    .map_or(self.0.as_str(), |(kind, _)| kind)
                    .into(),
            )
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PanelHandle {
    slot: usize,
    generation: u64,
}

#[derive(Clone, Debug)]
pub struct PanelFactory {
    pub kind: PanelTypeId,
    pub title: String,
    pub template: &'static str,
    pub reserved: Option<SurfaceId>,
    pub blueprint_asset: Option<String>,
}

impl PanelFactory {
    fn builtin(surface: SurfaceId, key: &str, title: &str, template: &'static str) -> Self {
        Self {
            kind: PanelTypeId(key.into()),
            title: title.into(),
            template,
            reserved: Some(surface),
            blueprint_asset: None,
        }
    }

    pub fn key(&self) -> &str {
        &self.kind.0
    }
}

pub fn builtin_factories() -> impl ExactSizeIterator<Item = PanelFactory> {
    [
        PanelFactory::builtin(SCENE, "scene", "Scene View", "ScenePane"),
        PanelFactory::builtin(HIERARCHY, "hierarchy", "Hierarchy", "HierarchyPane"),
        PanelFactory::builtin(INSPECTOR, "inspector", "Inspector", "InspectorPane"),
        PanelFactory::builtin(ASSETS, "assets", "Assets", "AssetsPane"),
        PanelFactory::builtin(CONSOLE, "console", "Console", "ConsolePane"),
        PanelFactory::builtin(ANIMATION, "animation", "Animation", "AnimationPane"),
    ]
    .into_iter()
}

pub struct PanelInstance {
    pub key: PanelInstanceKey,
    pub surface: SurfaceId,
    pub title: String,
    pub placeholder: bool,
    pub(crate) mount: Option<MountedBlueprint>,
    pub(crate) reload_bundle: bool,
    pub(crate) float_on_show: bool,
    pub(crate) inspector: Option<Box<crate::inspector::InspectorPanel>>,
    dirty: bool,
    queued: bool,
}

struct Slot {
    generation: u64,
    panel: Option<PanelInstance>,
}

pub struct PanelStore {
    factories: HashMap<PanelTypeId, PanelFactory>,
    slots: Vec<Slot>,
    free: Vec<usize>,
    by_key: HashMap<PanelInstanceKey, PanelHandle>,
    by_surface: HashMap<SurfaceId, PanelHandle>,
    next_surface: u64,
    queue: Vec<PanelHandle>,
    all_dirty: bool,
}

impl Default for PanelStore {
    fn default() -> Self {
        let mut store = Self {
            factories: HashMap::new(),
            slots: Vec::new(),
            free: Vec::new(),
            by_key: HashMap::new(),
            by_surface: HashMap::new(),
            next_surface: OVERLAY.0 + 1,
            queue: Vec::new(),
            all_dirty: true,
        };
        for factory in builtin_factories() {
            let key = PanelInstanceKey(factory.key().into());
            store.factories.insert(factory.kind.clone(), factory);
            store.open(key).expect("reserved built-in surface");
        }
        store
    }
}

impl PanelStore {
    pub fn instances(&self) -> impl Iterator<Item = &PanelInstance> {
        self.slots.iter().filter_map(|slot| slot.panel.as_ref())
    }

    pub(crate) fn inspectors_mut(
        &mut self,
    ) -> impl Iterator<Item = &mut crate::inspector::InspectorPanel> {
        self.slots
            .iter_mut()
            .filter_map(|slot| slot.panel.as_mut()?.inspector.as_deref_mut())
    }
    pub(crate) fn needs_sync(&self, id: SurfaceId) -> bool {
        self.surface(id)
            .is_some_and(|panel| panel.dirty || panel.reload_bundle)
    }

    pub fn get(&self, handle: PanelHandle) -> Option<&PanelInstance> {
        let slot = self.slots.get(handle.slot)?;
        if slot.generation != handle.generation {
            return None;
        }
        slot.panel.as_ref()
    }

    pub fn surface(&self, id: SurfaceId) -> Option<&PanelInstance> {
        self.get(*self.by_surface.get(&id)?)
    }

    pub(crate) fn surface_mut(&mut self, id: SurfaceId) -> Option<&mut PanelInstance> {
        let handle = self.by_surface.get(&id)?;
        self.slots[handle.slot].panel.as_mut()
    }

    pub fn factory(&self, key: &PanelInstanceKey) -> Option<&PanelFactory> {
        self.factories.get(&key.type_id())
    }

    pub fn extension_surface(&self, owner: &str, panel: &str) -> Option<SurfaceId> {
        let kind = PanelTypeId(format!("ext/{owner}/{panel}"));
        self.instances()
            .find(|item| item.key.type_id() == kind)
            .map(|item| item.surface)
    }

    pub(crate) fn reset_project(&mut self) {
        for instance in self.slots.iter_mut().filter_map(|s| s.panel.as_mut()) {
            if let Some(panel) = instance.inspector.as_mut() {
                panel.reset_project();
            }
        }
    }

    pub fn sync_extensions(&mut self, host: &ExtensionHost, replaced: Option<&str>) {
        let previous = self
            .factories
            .iter()
            .filter(|(_, f)| f.blueprint_asset.is_some())
            .map(|(kind, _)| kind.clone())
            .collect::<std::collections::HashSet<_>>();
        self.factories
            .retain(|_, factory| factory.reserved.is_some());
        for panel in host.catalog().panels() {
            let owner = host.owner(&panel.id).expect("installed owner");
            let name = &panel.id.as_str()[owner.len() + 1..];
            let kind = PanelTypeId(format!("ext/{owner}/{name}"));
            self.factories.insert(
                kind.clone(),
                PanelFactory {
                    kind,
                    title: panel.title.clone(),
                    template: "ExtensionPane",
                    reserved: None,
                    blueprint_asset: panel.blueprint_asset.clone(),
                },
            );
        }
        for panel in self.slots.iter_mut().filter_map(|slot| slot.panel.as_mut()) {
            if panel.key.as_str().starts_with("ext/") {
                let kind = panel.key.type_id();
                let factory = self.factories.get(&kind);
                let custom = factory.is_some_and(|f| f.blueprint_asset.is_some());
                panel.reload_bundle |= previous.contains(&kind) != custom
                    || (custom
                        && replaced.is_some()
                        && panel.key.as_str().split('/').nth(1) == replaced);
                panel.placeholder = factory.is_none();
                panel.title =
                    factory.map_or_else(|| "Extension Disabled".into(), |f| f.title.clone());
            }
        }
        self.mark_all();
    }

    pub fn open(&mut self, key: PanelInstanceKey) -> Result<PanelHandle> {
        if let Some(existing) = self.by_key.get(&key) {
            return Ok(*existing);
        }
        let factory = self.factory(&key);
        let locked = key.as_str().starts_with("inspector/locked/");
        let reserved = factory.and_then(|f| f.reserved).filter(|_| !locked);
        let placeholder = factory.is_none();
        let reload_bundle = factory.is_some_and(|f| f.blueprint_asset.is_some());
        let title = if locked {
            "Locked Inspector".into()
        } else {
            factory.map_or_else(|| "Extension Disabled".into(), |f| f.title.clone())
        };
        let surface = if let Some(id) = reserved {
            id
        } else {
            let id = SurfaceId(self.next_surface);
            self.next_surface = self
                .next_surface
                .checked_add(1)
                .context("No surface IDs left")?;
            id
        };
        let slot = self.free.pop().unwrap_or_else(|| {
            self.slots.push(Slot {
                generation: 0,
                panel: None,
            });
            self.slots.len() - 1
        });
        let handle = PanelHandle {
            slot,
            generation: self.slots[slot].generation,
        };
        let inspector = locked.then(|| {
            let mut panel = Box::<crate::inspector::InspectorPanel>::default();
            if let Some(id) = key
                .as_str()
                .strip_prefix("inspector/locked/")
                .and_then(|s| s.parse().ok())
            {
                panel.lock_to(id);
            }
            panel
        });
        self.slots[slot].panel = Some(PanelInstance {
            key: key.clone(),
            surface,
            title,
            placeholder,
            mount: None,
            reload_bundle,
            float_on_show: false,
            inspector,
            dirty: true,
            queued: true,
        });
        self.by_surface.insert(surface, handle);
        self.by_key.insert(key, handle);
        self.queue.push(handle);
        Ok(handle)
    }

    pub fn remove(&mut self, handle: PanelHandle) -> bool {
        let Some(panel) = self.get(handle) else {
            return false;
        };
        if panel.surface.0 <= OVERLAY.0 {
            return false;
        }
        let slot = &mut self.slots[handle.slot];
        let panel = slot.panel.take().expect("live handle");
        self.by_surface.remove(&panel.surface);
        self.by_key.remove(&panel.key);
        if let Some(next) = slot.generation.checked_add(1) {
            slot.generation = next;
            self.free.push(handle.slot);
        }
        true
    }

    pub(crate) fn mark(&mut self, id: SurfaceId) {
        let Some(&handle) = self.by_surface.get(&id) else {
            return;
        };
        let panel = self.slots[handle.slot]
            .panel
            .as_mut()
            .expect("live surface");
        panel.dirty = true;
        if !panel.queued {
            self.queue.push(handle);
            panel.queued = true;
        }
    }

    pub(crate) fn mark_all(&mut self) {
        self.all_dirty = true;
        for (index, slot) in self.slots.iter_mut().enumerate() {
            if let Some(panel) = &mut slot.panel {
                panel.dirty = true;
                if !panel.queued {
                    self.queue.push(PanelHandle {
                        slot: index,
                        generation: slot.generation,
                    });
                    panel.queued = true;
                }
            }
        }
    }

    pub(crate) fn take_dirty(&mut self, id: SurfaceId) -> bool {
        self.surface_mut(id)
            .is_some_and(|p| std::mem::take(&mut p.dirty))
    }

    pub(crate) fn drain_wakes(&mut self, out: &mut Vec<SurfaceId>) -> bool {
        let all = std::mem::take(&mut self.all_dirty);
        for handle in self.queue.drain(..) {
            let slot = &mut self.slots[handle.slot];
            if slot.generation == handle.generation
                && let Some(panel) = &mut slot.panel
            {
                panel.queued = false;
                if panel.dirty && panel.surface != SCENE {
                    out.push(panel.surface);
                }
            }
        }
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_editor_core::{
        EditorExtensionBundle, EditorPanelDescriptor, EditorPanelDock, ExtensionContribution,
    };

    #[test]
    fn two_missing_instances_keep_the_saved_geometry_and_reclaim_their_surfaces() {
        let (layout, mut keys, builtins) = default_layout().unwrap();
        let mut dock = Dockspace::from_layout(layout, workspace_policy()).unwrap();
        let inspector = dock.item_location(builtins[&INSPECTOR]).unwrap().node;
        let bottom = dock.item_location(builtins[&ASSETS]).unwrap().node;
        let names = ["ext/sample.loot/weights/one", "ext/sample.loot/weights/two"];
        for (name, node) in names.into_iter().zip([inspector, bottom]) {
            dock.add_item(
                keys.ensure_item(name),
                node,
                dockspace::DropZone::Center,
                None,
            )
            .unwrap();
        }
        let bytes = dock
            .save_document(&keys, None)
            .unwrap()
            .to_json_bytes()
            .unwrap();
        let (restored, keys, _) = validate_document_json(&bytes).unwrap();
        let mut store = PanelStore::default();
        let handles = names.map(|name| store.open(PanelInstanceKey::parse(name).unwrap()).unwrap());
        let surfaces = handles.map(|handle| {
            let instance = store.get(handle).unwrap();
            assert!(instance.placeholder);
            assert_eq!(instance.title, "Extension Disabled");
            assert!(instance.surface.0 > OVERLAY.0);
            instance.surface
        });
        assert_ne!(surfaces[0], surfaces[1]);
        let mut host = ExtensionHost::default();
        let lease = host
            .install(ExtensionContribution {
                inspector_fields: vec![],
                owner: "sample.loot".into(),
                commands: vec![],
                bundle: EditorExtensionBundle {
                    panels: vec![EditorPanelDescriptor {
                        id: EditorExtensionId::new("sample.loot.weights").unwrap(),
                        title: "Weights".into(),
                        blueprint_asset: None,
                        default_dock: EditorPanelDock::Right,
                    }],
                    ..Default::default()
                },
            })
            .unwrap();
        store.sync_extensions(&host, None);
        for (handle, surface) in handles.into_iter().zip(surfaces) {
            let instance = store.get(handle).unwrap();
            assert_eq!(instance.surface, surface);
            assert_eq!(instance.title, "Weights");
            assert!(!instance.placeholder);
        }
        assert_eq!(
            restored
                .save_document(&keys, None)
                .unwrap()
                .to_json_bytes()
                .unwrap(),
            bytes
        );
        host.remove(&lease).unwrap();
        store.sync_extensions(&host, None);
        assert!(
            handles
                .iter()
                .all(|&handle| store.get(handle).unwrap().placeholder)
        );
        assert!(store.remove(handles[0]));
        let fresh = store
            .open(PanelInstanceKey::parse(names[0]).unwrap())
            .unwrap();
        assert_ne!(handles[0], fresh);
        assert!(store.get(handles[0]).is_none());
        let mut wakes = Vec::new();
        store.drain_wakes(&mut wakes);
        assert!(!wakes.contains(&surfaces[0]));
        assert!(wakes.contains(&store.get(fresh).unwrap().surface));
        for invalid in ["ext/../weights/one", "ext/sample.loot/weights/", "unknown"] {
            let bad = String::from_utf8(bytes.clone())
                .unwrap()
                .replace(names[0], invalid);
            assert!(validate_document_json(bad.as_bytes()).is_err());
        }
    }
}
