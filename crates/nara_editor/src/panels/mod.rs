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

/// Seeds shared bindings present across all five dockable editor panes.
pub fn seed_shared(store: &mut DataStore, project_name: &str, project_open: bool, trusted: bool) {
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
