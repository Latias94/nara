use serde_json::{Value, json};

pub(super) const HUD: &str = r#"@fret(1)

extern readonly pulses: Int = "hud.pulses"
action pulse() = "hud.pulse"

export component Hud() {
    stack(key: "pulse", w: 144px, h: 48px, bg: #243f52) {
        on press => emit pulse()
        text(f"Pulses {pulses}", hit: .none)
    }
}"#;

pub(super) fn items() -> Vec<Value> {
    vec![
        json!({"name":"@fret(1)","filename":"hud.fret","snippet":HUD,
        "packages":["@fret_ui/app","@fret_ui/icons"],
        "kit":"Cook provides app components and icons. Reserve @fret_ui/ for kit packages. Export the mounted component by name.",
        "material":r#"frame(w: 20px, h: 20px) @material("panel.ui.wesl")"#,
        "material_rules":"Literal .ui.wesl or .ui.wgsl asset path with nara.fret-shader metadata. Omit parameters or use an empty record. Cook resolves this dependency via the host bus.",
        "runtime":"Bind a UiBindable resource with bind_ui_resource. Retain UiOverlay::id and query Ui::document or Ui::surface_mode. Filter UiActionEvent by ui and name.",
        "surface_discovery":{"Ui::surface_ids":false,"alternative":"Track mounted UiId values. Use Ui::world_ui_id for a world panel."},
        "workflow":["nara check --scope ui","nara ui compile hud.fret -o hud.fretb","nara build"],
        "delivery":"Use UiDocument::from_fretb_with_bindings for embedded bytecode or UiOverlay::from_asset for cooked bundles. Source compilation requires ui-source."}),
    ]
}
