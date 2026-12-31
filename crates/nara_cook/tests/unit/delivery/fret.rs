use std::{fs, path::Path};

use nara_asset::{
    cooked::{NpakArchive, NpakEntryKind},
    fret::{FretAtlasAsset, FretDocumentAsset, FretShaderAsset},
};

use super::{DeliveryError, ProjectTrust, cook_project, fixture};

const HUD: &str = "0193a100-1111-7000-8000-000000000071";
const ATLAS: &str = "0193a100-1111-7000-8000-000000000072";
const SHADER: &str = "0193a100-1111-7000-8000-000000000073";
const COMPONENT: &str = "0193a100-1111-7000-8000-000000000074";

fn write(root: &Path, name: &str, id: &str, importer: &str, source: &str) {
    fs::write(root.join(name), source).unwrap();
    fs::write(
        root.join(format!("{name}.meta")),
        format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
    )
    .unwrap();
}

fn select_asset(project: &Path, id: &str) {
    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = 'Fret fixture'\nversion = '0.1.0'\n[delivery]\nassets = ['{id}']\n"
        ),
    )
    .unwrap();
}

#[test]
fn cook_packages_a_fret_template_atlas_image_and_complete_shader() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    fixture(project);
    select_asset(project, HUD);
    let assets = project.join("assets");
    write(
        &assets,
        "hud.fret",
        HUD,
        "nara.fret",
        r#"@fret(1)

import "./panel.fret" as child

export component Hud() {
    child::Panel()
    frame(w: 20px, h: 20px) @material("pulse.ui.wesl")
}"#,
    );
    write(
        &assets,
        "panel.fret",
        COMPONENT,
        "nara.fret",
        r#"@fret(1)

export component Panel() {
    sprite(w: 10px, h: 10px, texture: asset("status.atlas.json/tile"))
}"#,
    );
    write(
        &assets,
        "status.atlas.json",
        ATLAS,
        "nara.fret-atlas",
        r#"{
        "frames": {"tile": {"frame": {"x": 0, "y": 0, "w": 16, "h": 16}}},
        "meta": {"image": "pixel.png", "size": {"w": 16, "h": 16}}
    }"#,
    );
    write(
        &assets,
        "pulse.ui.wesl",
        SHADER,
        "nara.fret-shader",
        r#"
        import nara::core::math::unit;
        @vertex fn vs_main(@builtin(vertex_index) vertex: u32, @builtin(instance_index) instance: u32) -> FretVertex {
            return fret_quad_vertex(vertex, instance, 0.0);
        }
        @fragment fn fs_main(input: FretVertex) -> @location(0) vec4f {
            let item = fret_instances[input.instance];
            let opacity = fret_clip_coverage(input, item.clip) * fret_material_opacity(item);
            return fret_target_color(vec4f(unit(vec3f(1.0), vec3f(0.0)), 1.0) * opacity);
        }
    "#,
    );

    let report = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let archive = NpakArchive::from_bytes(fs::read(report.archive).unwrap()).unwrap();
    let read = |id: &str, kind| archive.read_kind(id.parse().unwrap(), kind).unwrap();
    let doc = FretDocumentAsset::from_cooked(&read(HUD, NpakEntryKind::FretBundle)).unwrap();
    assert!(doc.embedded().next().is_none());
    assert!(archive.entry(COMPONENT.parse().unwrap()).is_none());
    assert_eq!(
        doc.resource("pulse.ui.wesl").unwrap().kind,
        NpakEntryKind::FretShader
    );
    assert_eq!(
        doc.resource("status.atlas.json").unwrap().kind,
        NpakEntryKind::FretAtlas
    );

    let atlas = FretAtlasAsset::from_cooked(&read(ATLAS, NpakEntryKind::FretAtlas)).unwrap();
    assert_eq!(atlas.sprite("tile").unwrap().uv, [0.0, 0.0, 1.0, 1.0]);
    assert!(
        archive
            .read_product_kind(atlas.pages()[0].image, NpakEntryKind::Image)
            .is_ok()
    );
    let shader = FretShaderAsset::from_cooked(&read(SHADER, NpakEntryKind::FretShader)).unwrap();
    assert!(shader.wgsl().contains("struct FretVertex"));
    assert!(!shader.wgsl().contains("import "));
    nara_ui::authoring::validate_fret_shader(shader.wgsl()).unwrap();
    nara_ui::load_fret_bundle(&doc).unwrap();
}

#[test]
fn cooked_password_input_binds_the_secret_extern_privately() {
    use nara_ui::{UiDocument, UiValue, core::layout::ViewportMetrics, data::PathPrivacy};

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    fixture(project);
    select_asset(project, HUD);
    write(
        &project.join("assets"),
        "login.fret",
        HUD,
        "nara.fret",
        r#"@fret(1)
import { PasswordInput } from "@fret_ui/app"
extern password: String = "login.password"
export component Login() {
    PasswordInput(value <=> password)
}"#,
    );
    let report = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let archive = NpakArchive::from_bytes(fs::read(report.archive).unwrap()).unwrap();
    let cooked = archive
        .read_kind(HUD.parse().unwrap(), NpakEntryKind::FretBundle)
        .unwrap();
    let asset = FretDocumentAsset::from_cooked(&cooked).unwrap();
    assert_eq!(asset.bindings().externs, ["login.password"]);
    let mut document =
        UiDocument::from_fretb_with_bindings(asset.fretb(), "Login", asset.bindings().clone())
            .unwrap();
    let path = document.data().find_path("login.password").unwrap();
    let secret = UiValue::Str("fixture-password".into());
    assert_eq!(document.data().privacy(path), Some(PathPrivacy::Secret));
    assert!(!document.host_contract().paths.contains("login.password"));
    assert!(document.data_mut().set(path, secret.clone()));
    document
        .prepare(ViewportMetrics::new([320.0, 120.0]), 1.0, 0.0)
        .unwrap();
    assert!(
        document
            .tree()
            .find_by_key(document.root(), "password_input")
            .is_some()
    );
    assert_eq!(document.data().get(path), Some(&secret));
    assert_eq!(document.data().public_value(path), None);
    assert_eq!(document.data().snapshot(), Default::default());
}

#[test]
fn cook_rejects_shader_and_fret_authoring_sources_marked_raw() {
    for file in [
        "hud.FRET",
        "hud.ATLAS.JSON",
        "style.WGSL",
        "style.UI.WGSL",
        "style.UI.WESL",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path();
        fixture(project);
        select_asset(project, HUD);
        write(&project.join("assets"), file, HUD, "nara.raw", "source");

        let result = cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
        assert!(
            matches!(result, Err(DeliveryError::Asset { ref path, ref message, .. })
                if path == &format!("assets/{file}") && message == "authoring files require a cooked importer"),
            "{file} should fail Cook with an authoring importer diagnostic"
        );
        assert!(
            !nara_core::ProjectWorkspaceLayout::new(project)
                .cook_archive()
                .exists()
        );
    }
}

#[test]
fn cook_rechecks_fret_atlas_extent_and_keeps_the_last_archive() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    fixture(project);
    select_asset(project, ATLAS);
    let assets = project.join("assets");
    write(
        &assets,
        "status.atlas.json",
        ATLAS,
        "nara.fret-atlas",
        r#"{
        "frames": {"tile": {"frame": {"x": 0, "y": 0, "w": 16, "h": 16}}},
        "meta": {"image": "pixel.png", "size": {"w": 16, "h": 16}}
    }"#,
    );
    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let archive = cook().unwrap().archive;
    let published = fs::read(&archive).unwrap();
    fs::write(
        assets.join("pixel.png"),
        include_bytes!("../../fixtures/relay-deck.png"),
    )
    .unwrap();

    for _ in 0..2 {
        let error = cook().unwrap_err();
        assert!(
            matches!(&error, DeliveryError::Asset { path, message, .. }
                if path == "assets/status.atlas.json" && message.contains("16x16") && message.contains("16x8")),
            "unexpected Cook error: {error}"
        );
        assert_eq!(fs::read(&archive).unwrap(), published);
    }
}
