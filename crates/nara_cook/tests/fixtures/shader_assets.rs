const SHARED_MODULE: &str = "0193a100-1111-7000-8000-000000000008";
const SHADER_3D: &str = "0193a100-1111-7000-8000-000000000009";
const GAIN: &str = "fn gain() -> f32 { return 0.25; }";
const LIGHTING_3D: &str = r#"
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return input.shaded_color;
}
"#;

fn write_asset(assets: &Path, name: &str, id: &str, importer: &str, settings: &str, source: &str) {
    fs::write(assets.join(name), source).unwrap();
    fs::write(
        assets.join(format!("{name}.meta")),
        format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: {settings})"#),
    )
    .unwrap();
}

fn declare_assets(project: &Path, ids: &[&str]) {
    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = 'Material Cook'\nversion = '0.1.0'\n[delivery]\nassets = {ids:?}\n"
        ),
    )
    .unwrap();
}
