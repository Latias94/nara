#![forbid(unsafe_code)]

//! Native Nara Editor built directly on `fret-host`, `dockspace`, `@fret_ui/studio`,
//! `nara_editor_core`, `nara_editor_gizmo`, and shared-device zero-copy Nara viewports.

pub mod app;
pub mod blueprints;
pub mod docking;
mod icons;
pub mod inspector;
pub mod panels;
pub mod verify;
pub mod viewport;
pub mod workspace;

#[cfg(test)]
mod tests {
    use crate::{
        blueprints::{
            compile_editor_blueprint, editor_text_cache, find_key, mount_pane_surface,
            with_workbench_stack,
        },
        inspector::InspectorPanel,
        panels::{
            assets::AssetsPanel, console::ConsolePanel, hierarchy::HierarchyPanel, seed_shared,
        },
    };
    use fret_data::DataStore;

    #[test]
    fn editor_fret_blueprints_compile_and_mount_all_six_panes() {
        with_workbench_stack(|| {
            let blueprint = compile_editor_blueprint().expect("compile Nara editor .fret package");
            let mut text = editor_text_cache(false);

            for (template, seed_fn) in [
                (
                    "ScenePane",
                    Box::new(|s: &mut DataStore| {
                        seed_shared(s, "Test", true, true);
                        crate::app::seed_scene_store(s);
                    }) as Box<dyn Fn(&mut DataStore)>,
                ),
                (
                    "HierarchyPane",
                    Box::new(|s: &mut DataStore| {
                        seed_shared(s, "Test", true, true);
                        HierarchyPanel::seed(s);
                    }),
                ),
                (
                    "InspectorPane",
                    Box::new(|s: &mut DataStore| {
                        seed_shared(s, "Test", true, true);
                        InspectorPanel::seed(s);
                    }),
                ),
                (
                    "AssetsPane",
                    Box::new(|s: &mut DataStore| {
                        seed_shared(s, "Test", true, true);
                        AssetsPanel::seed(s);
                    }),
                ),
                (
                    "AnimationPane",
                    Box::new(|s: &mut DataStore| {
                        seed_shared(s, "Test", true, true);
                        InspectorPanel::seed_timeline(s);
                    }),
                ),
                (
                    "ConsolePane",
                    Box::new(|s: &mut DataStore| {
                        seed_shared(s, "Test", true, true);
                        ConsolePanel::seed(s);
                        crate::panels::set_value(
                            s,
                            "nara.console.rows",
                            crate::panels::list([crate::panels::obj([
                                ("id", fret_core::UiValue::U64(1)),
                                ("time", "#0001".into()),
                                ("level", fret_core::UiValue::U64(0)),
                                ("level_label", fret_core::UiValue::Null),
                                ("message", "Ready".into()),
                                ("repeats", fret_core::UiValue::I64(1)),
                                ("detail", "".into()),
                            ])]),
                        );
                    }),
                ),
            ] {
                let mut store = DataStore::new();
                seed_fn(&mut store);
                let (surface, _mount) =
                    mount_pane_surface(blueprint.clone(), template, store, &mut text)
                        .unwrap_or_else(|e| panic!("failed to mount {template}: {e:#}"));
                if template == "ScenePane" {
                    assert!(find_key(&surface, "viewport").is_ok());
                }
            }
        })
        .expect("workbench thread completed");
    }
}
