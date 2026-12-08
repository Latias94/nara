#![cfg(feature = "material")]

use nara_render_core::material::MaterialParameterKind;

use nara_render_core::shader::*;

const BINDINGS: &str = r"
@group(0) @binding(0) var scene: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
";
const FRAGMENT: &str = r"
@fragment
fn fs_main(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return textureSample(scene, linear_sampler, position.xy / vec2f(textureDimensions(scene)));
}
";
const VERTEX: &str = r"
@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    let vertices = array(vec2f(-1.0, -1.0), vec2f(3.0, -1.0), vec2f(-1.0, 3.0));
    return vec4f(vertices[index], 0.0, 1.0);
}
";

#[test]
fn accepts_stock_vertex_or_an_exact_authored_vertex_and_reflects_uniforms() {
    let wgsl = format!("{BINDINGS}{FRAGMENT}");
    let stock = PostProcessShaderAsset::from_cooked(wgsl.as_bytes()).unwrap();
    assert_eq!(stock.wgsl(), wgsl);
    assert!(!stock.has_custom_vertex());
    assert!(stock.parameter_layout().is_none());
    let vertex = format!(
        "{wgsl}{VERTEX}\nstruct Params {{ scale: vec3f, alpha: f32, mode: u32 }};\n\
         @group(0) @binding(2) var<uniform> params: Params;"
    );
    let authored = PostProcessShaderAsset::from_wgsl(vertex).unwrap();
    assert!(authored.has_custom_vertex());
    assert_ne!(stock.content_hash(), authored.content_hash());
    let layout = authored.parameter_layout().unwrap();
    assert_eq!(layout.byte_size(), 32);
    assert!(
        layout
            .fields()
            .iter()
            .map(|field| (field.name(), field.kind(), field.offset()))
            .eq([
                ("scale", MaterialParameterKind::Vec3, 0),
                ("alpha", MaterialParameterKind::F32, 12),
                ("mode", MaterialParameterKind::U32, 16),
            ])
    );
}

#[test]
fn rejects_invalid_stages_signatures_and_overrides() {
    let valid = format!("{BINDINGS}{FRAGMENT}");
    let cases = [
        (format!("{BINDINGS}{VERTEX}"), "require a fragment entry"),
        (
            format!("{valid}\n@compute @workgroup_size(1) fn compute_only() {{}}"),
            "only fragment fs_main",
        ),
        (
            valid.replace("fs_main", "fs_filter"),
            "only fragment fs_main",
        ),
        (
            format!(
                "{BINDINGS}\n@fragment fn fs_main() -> @location(0) vec4f {{ return vec4f(1.0); }}"
            ),
            "fs_main must take",
        ),
        (
            format!(
                "{BINDINGS}\n@fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec3f {{ return pixel.xyz; }}"
            ),
            "fs_main must take",
        ),
        (
            format!(
                "{valid}{}",
                VERTEX.replace("vertex_index", "instance_index")
            ),
            "vs_main must take",
        ),
        (
            format!("{valid}\noverride unused_gain: f32 = 0.5;"),
            "cannot declare overrides",
        ),
    ];
    for (source, expected) in cases {
        let error = validate_post_process_wgsl(&source).unwrap_err();
        assert!(
            matches!(&error, PostProcessShaderError::Abi(message) if message.contains(expected)),
            "{error}"
        );
    }
}

#[test]
fn rejects_unused_or_illegal_resource_declarations_and_vertex_access() {
    let fragment =
        "@fragment fn fs_main(@builtin(position) p: vec4f) -> @location(0) vec4f { return p; }";
    let valid = format!("{BINDINGS}{fragment}");
    let cases = [
        (fragment.to_owned(), "require a texture_2d<f32>"),
        (valid.replace("@group(0)", "@group(1)"), "only @group(0)"),
        (
            valid.replace("texture_2d<f32>", "texture_2d<u32>"),
            "@binding(0)",
        ),
        (
            valid.replace("texture_2d<f32>", "texture_multisampled_2d<f32>"),
            "@binding(0)",
        ),
        (
            valid.replace(
                "var linear_sampler: sampler",
                "var linear_sampler: sampler_comparison",
            ),
            "@binding(1)",
        ),
        (
            format!("{valid}\n@group(0) @binding(1) var second_sampler: sampler;"),
            "@binding(1)",
        ),
        (
            format!("{valid}\n@group(0) @binding(2) var<storage, read> input: array<f32>;"),
            "@binding(2)",
        ),
        (
            format!(
                "{valid}\nstruct Params {{ matrix: mat4x4f }};\n\
                 @group(0) @binding(2) var<uniform> params: Params;"
            ),
            "unsupported parameter member 'matrix'",
        ),
        (
            format!(
                "{valid}{}",
                VERTEX.replace("0.0, 1.0);", "f32(textureDimensions(scene).x), 1.0);"),
            ),
            "vs_main cannot access fragment resources",
        ),
    ];
    for (source, expected) in cases {
        let error = validate_post_process_wgsl(&source).unwrap_err();
        assert!(
            matches!(&error, PostProcessShaderError::Abi(message) if message.contains(expected)),
            "{error}"
        );
    }
}

#[cfg(feature = "shader-wesl")]
#[test]
fn lowered_abi_diagnostics_point_to_the_authored_declaration() {
    use nara_render_core::shader::{WeslSource, compile_post_process_wesl};

    let valid = format!("{BINDINGS}{FRAGMENT}");
    let source = format!("{valid}\n@group(1) @binding(8) var unused_texture: texture_2d<f32>;");
    let diagnostic = compile_post_process_wesl(
        WeslSource::new("effects/filter.post.wesl", &source),
        |_, _| unreachable!(),
    )
    .unwrap_err()
    .to_string();
    let line = source.lines().count();
    assert!(
        diagnostic.contains(&format!("effects/filter.post.wesl:{line}:")),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("only @group(0)"), "{diagnostic}");
}

#[cfg(feature = "runtime")]
#[test]
fn render_plugin_loads_cooked_shaders_and_rejects_bad_wgsl() {
    use nara_app::{App, RuntimeInstance};
    use nara_asset::{
        AssetAppExt, AssetLoadError, AssetPlugin, AssetServer, Assets, NpakEntryKind,
        RuntimeAssetMode, RuntimeAssetSource, load_asset_sync, source::asset_id_path,
    };
    use nara_core::{AssetId, vfs::MemoryAssetSource};

    let [good, bad]: [AssetId; 2] = [
        "0193a100-1111-7000-8000-000000000061".parse().unwrap(),
        "0193a100-1111-7000-8000-000000000062".parse().unwrap(),
    ];
    let wgsl = format!("{BINDINGS}{FRAGMENT}");
    let mut files = MemoryAssetSource::new();
    files.insert(&asset_id_path(good), wgsl.as_bytes()).unwrap();
    files
        .insert(
            &asset_id_path(bad),
            b"@compute @workgroup_size(1) fn compute_only() {}",
        )
        .unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, nara_render_core::RenderPlugin::default()))
        .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        files,
        [good, bad].map(|id| (id, NpakEntryKind::PostProcessShader)),
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<PostProcessShaderAsset>(world, good).unwrap();
    assert_eq!(
        world
            .resource::<Assets<PostProcessShaderAsset>>()
            .get(handle)
            .unwrap()
            .wgsl(),
        wgsl
    );
    let error = load_asset_sync::<PostProcessShaderAsset>(world, bad).unwrap_err();
    assert!(matches!(error, AssetLoadError::Decode { source, .. }
        if matches!(source.downcast_ref::<PostProcessShaderError>(), Some(PostProcessShaderError::Abi(_)))));

    let mut app = App::new();
    app.add_plugin(nara_render_core::RenderPlugin::default())
        .unwrap();
    app.add_plugin(AssetPlugin).unwrap();
    let runtime = RuntimeInstance::start(app).unwrap();
    assert!(
        runtime
            .world()
            .resource::<AssetServer>()
            .loader_registry()
            .contains::<PostProcessShaderAsset>()
    );
    runtime.finish().unwrap();
}
