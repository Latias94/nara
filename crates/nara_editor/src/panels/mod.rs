pub mod assets;
pub mod console;
pub mod hierarchy;

use std::sync::Arc;

use fret_core::UiValue;
use fret_data::DataStore;

pub fn set_value(store: &mut DataStore, name: &str, value: UiValue) {
    let path = store.path(name);
    if store.get(path) != Some(&value) {
        let updated = store.set(path, value);
        debug_assert!(
            updated,
            "Fret DataStore rejected write to `{name}` (extern schema mismatch or read-only)"
        );
    }
}

/// Rows whose IDs are their one-based display positions (tabs and profiler samples).
/// Only a resize changes the list shape. Stable rows can keep their backing allocations.
pub(crate) fn sync_indexed_rows<const N: usize>(
    store: &mut DataStore,
    name: &str,
    count: usize,
    fields: impl Fn(usize) -> [(&'static str, UiValue); N],
) {
    use fret_data::store::ValueStep::{Field, Index};

    let path = store.path(name);
    let current = store.get(path).and_then(UiValue::as_list);
    if current.is_none_or(|rows| rows.len() != count) {
        let rows = (0..count).map(|index| {
            let id = ("id", UiValue::U64(index as u64 + 1));
            obj(std::iter::once(id).chain(fields(index)))
        });
        set_value(store, name, list(rows));
        return;
    }
    for index in 0..count {
        for (key, value) in fields(index) {
            let _ = store.update_in_place(path, &[Index(index), Field(key)], value);
        }
    }
}

pub fn set_str(store: &mut DataStore, name: &str, text: impl AsRef<str>) {
    let text = text.as_ref();
    let path = store.path(name);
    if store.get(path).and_then(UiValue::as_str) != Some(text) {
        let updated = store.set(path, UiValue::Str(text.into()));
        debug_assert!(
            updated,
            "Fret DataStore rejected string write to `{name}` (extern schema mismatch or read-only)"
        );
    }
}

pub fn set_bool(store: &mut DataStore, name: &str, value: bool) {
    set_value(store, name, UiValue::Bool(value));
}

pub fn set_i64(store: &mut DataStore, name: &str, value: i64) {
    set_value(store, name, UiValue::I64(value));
}

pub fn get_str<'a>(store: &'a DataStore, name: &str) -> Option<&'a str> {
    store.get(store.find_path(name)?)?.as_str()
}

pub fn get_bool(store: &DataStore, name: &str) -> Option<bool> {
    store.get(store.find_path(name)?)?.as_bool()
}

pub fn obj(fields: impl IntoIterator<Item = (&'static str, UiValue)>) -> UiValue {
    let mut map = std::collections::BTreeMap::new();
    for (key, value) in fields {
        map.insert(key.into(), value);
    }
    UiValue::Object(Arc::new(map))
}

pub fn list(items: impl IntoIterator<Item = UiValue>) -> UiValue {
    UiValue::List(Arc::from_iter(items))
}

/// Logical extents shared by host placement and the mounted popup panels.
pub(crate) struct PopupPlacement {
    width: f32,
    height: f32,
}

impl PopupPlacement {
    pub(crate) const CONTEXT: Self = Self {
        width: 224.,
        height: 240.,
    };
    pub(crate) const MENU: Self = Self {
        width: 266.,
        height: 0.,
    };
    pub(crate) const HISTORY: Self = Self {
        width: 380.,
        height: 0.,
    };

    pub(crate) fn place(self, point: [f32; 2], available: [f32; 2]) -> [f32; 2] {
        [
            point[0].clamp(0., (available[0] - self.width).max(0.)),
            point[1].clamp(0., (available[1] - self.height).max(0.)),
        ]
    }
}

/// Seeds shared bindings present across all dockable editor panes.
pub fn seed_shared(store: &mut DataStore, project_name: &str, project_open: bool, trusted: bool) {
    for (name, value) in [
        ("nara.menu.header_height", crate::docking::HEADER_HEIGHT),
        ("nara.menu.width", PopupPlacement::MENU.width),
        ("nara.menu.history_width", PopupPlacement::HISTORY.width),
        (
            "nara.hierarchy.context_width",
            PopupPlacement::CONTEXT.width,
        ),
        (
            "nara.hierarchy.context_height",
            PopupPlacement::CONTEXT.height,
        ),
    ] {
        set_value(store, name, UiValue::F64(value.into()));
    }
    set_bool(store, "nara.window.macos", cfg!(target_os = "macos"));
    set_bool(store, "nara.play.active", false);
    set_str(store, "nara.play.status_label", "Idle");
    set_bool(store, "nara.play.can_start", trusted && project_open);
    set_bool(store, "nara.play.can_pause", false);
    set_bool(store, "nara.play.can_step", false);
    set_bool(store, "nara.play.can_stop", false);
    set_str(store, "nara.play.steps_label", "");
    set_bool(store, "nara.project.trusted", trusted);
    set_str(store, "nara.project.name", project_name);
    set_bool(store, "nara.project.open", project_open);
    set_str(store, "nara.project.path_input", "reference-game");
    set_i64(store, "nara.live.count", 0);
    set_bool(store, "nara.live.post_play_open", false);
    set_str(store, "nara.live.post_play_summary", "");
}

#[test]
fn indexed_updates_reuse_rows_and_only_dirty_the_changed_path() {
    let mut store = DataStore::new();
    let tabs = store.path("nara.scene.tabs");
    let other = store.path("nara.hierarchy.rows");
    set_value(&mut store, "nara.hierarchy.rows", list([]));
    let publish = |store: &mut DataStore, active| {
        sync_indexed_rows(store, "nara.scene.tabs", 2, |i| {
            [("active", UiValue::Bool(i == active))]
        });
    };
    publish(&mut store, 0);
    let before = store.value_revision();
    let unrelated = store.revision(other);
    publish(&mut store, 0);
    assert_eq!(store.value_revision(), before);
    publish(&mut store, 1);
    assert_eq!(store.revision(other), unrelated);
    assert_eq!(
        store.get(tabs),
        Some(&list([
            obj([("id", UiValue::U64(1)), ("active", UiValue::Bool(false))]),
            obj([("id", UiValue::U64(2)), ("active", UiValue::Bool(true))]),
        ]))
    );
}
