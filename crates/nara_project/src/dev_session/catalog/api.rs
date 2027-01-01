use super::FindTopic;
use serde_json::{Value, json};
use syn::{Item, UseTree, Visibility, punctuated::Punctuated};

// Names come from public syntax. Glob targets remain explicit until a consumer resolves them.
fn exports(tree: &UseTree, prefix: &str, names: &mut Vec<String>) {
    match tree {
        UseTree::Path(p) => exports(&p.tree, &format!("{prefix}{}::", p.ident), names),
        UseTree::Group(g) => {
            for item in &g.items {
                exports(item, prefix, names);
            }
        }
        UseTree::Name(n) if n.ident == "self" => {
            if let Some(parent) = prefix.trim_end_matches("::").rsplit("::").next() {
                names.push(parent.to_owned());
            }
        }
        UseTree::Name(n) => names.push(n.ident.to_string()),
        UseTree::Rename(r) if r.rename != "_" => names.push(r.rename.to_string()),
        UseTree::Rename(_) => (),
        UseTree::Glob(_) => names.push(format!("{prefix}*")),
    }
}

struct Setter(syn::Ident);
impl syn::parse::Parse for Setter {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        let name = input.parse()?;
        let args;
        syn::parenthesized!(args in input);
        args.parse::<syn::FnArg>()?;
        Ok(Self(name))
    }
}

fn collect(items: &[Item], names: &mut Vec<String>) -> syn::Result<()> {
    let public = |vis: &Visibility| matches!(vis, Visibility::Public(_));
    for item in items {
        match item {
            Item::Struct(i) if public(&i.vis) => names.push(i.ident.to_string()),
            Item::Enum(i) if public(&i.vis) => names.push(i.ident.to_string()),
            Item::Trait(i) if public(&i.vis) => names.push(i.ident.to_string()),
            Item::Type(i) if public(&i.vis) => names.push(i.ident.to_string()),
            Item::Const(i) if public(&i.vis) => names.push(i.ident.to_string()),
            Item::Fn(i) if public(&i.vis) => names.push(i.sig.ident.to_string()),
            Item::Use(i) if public(&i.vis) => exports(&i.tree, "", names),
            Item::Mod(i) if public(&i.vis) => {
                if let Some((_, body)) = &i.content {
                    collect(body, names)?;
                }
            }
            Item::Impl(i) if i.trait_.is_none() => {
                let syn::Type::Path(ty) = i.self_ty.as_ref() else {
                    continue;
                };
                let Some(owner) = ty.path.segments.last() else {
                    continue;
                };
                let mut method = |name: &syn::Ident| names.push(format!("{}::{name}", owner.ident));
                for member in &i.items {
                    match member {
                        syn::ImplItem::Fn(f) if public(&f.vis) => method(&f.sig.ident),
                        // This engine macro emits one pub const fn per method(field: Type).
                        syn::ImplItem::Macro(m) if m.mac.path.is_ident("render_setters") => {
                            for setter in m.mac.parse_body_with(
                                Punctuated::<Setter, syn::Token![,]>::parse_terminated,
                            )? {
                                method(&setter.0);
                            }
                        }
                        _ => (),
                    }
                }
            }
            _ => (),
        }
    }
    // A facade can expose a private inline module through a public glob,
    // including a nested prelude's pub use crate::authoring::*.
    for item in items {
        if let Item::Mod(i) = item
            && !public(&i.vis)
            && let Some((_, body)) = &i.content
            && (names.contains(&format!("{}::*", i.ident))
                || names.contains(&format!("crate::{}::*", i.ident)))
        {
            collect(body, names)?;
        }
    }
    Ok(())
}

/// Extracts names, explicit re-exports and Type::method pairs across cfg branches.
/// Does not expand arbitrary procedural macros or resolve wildcard imports.
pub fn extract_public_rust_items(source: &str) -> Result<Vec<String>, String> {
    let file = syn::parse_file(source).map_err(|e| e.to_string())?;
    let mut names = Vec::new();
    collect(&file.items, &mut names).map_err(|e| e.to_string())?;
    names.sort_unstable();
    names.dedup();
    Ok(names)
}

const PROFILES: &[(&str, &[&str])] = &[
    ("headless", &["runtime-profile"]),
    (
        "2d",
        &[
            "runtime-profile",
            "physics-2d",
            "render-2d",
            "camera-rig-2d",
            "picking-2d",
            "scene-cooked",
            "content",
        ],
    ),
    (
        "3d",
        &[
            "runtime-profile",
            "physics-3d",
            "render-3d",
            "camera-rig-3d",
            "picking-3d",
            "ragdoll",
            "scene-cooked",
            "content",
        ],
    ),
    (
        "full-2d",
        &[
            "2d",
            "nav-2d",
            "audio-device",
            "desktop-winit",
            "gamepad",
            "presentation-ui",
            "replay",
            "web-save",
        ],
    ),
    (
        "full-3d",
        &[
            "3d",
            "world-3d",
            "gi-3d",
            "nav-3d",
            "audio-device",
            "audio-occlusion-3d",
            "desktop-winit",
            "gamepad",
            "presentation-ui",
            "replay",
            "web-save",
        ],
    ),
    (
        "dev-2d",
        &[
            "full-2d",
            "nav-bake-2d",
            "asset-image-import",
            "asset-image-raster",
            "shader-wesl",
            "debug-hud",
            "ui-source",
            "texture-gen",
            "geometry-gen",
        ],
    ),
    (
        "dev-3d",
        &[
            "full-3d",
            "nav-bake-3d",
            "asset-image-import",
            "asset-image-raster",
            "asset-hdr-import",
            "shader-wesl",
            "debug-hud",
            "ui-source",
            "texture-gen",
            "geometry-gen",
        ],
    ),
];

fn profile(name: &str, includes: &[&str]) -> Value {
    let shipping = !name.starts_with("dev-");
    let mut excludes = vec!["nara_editor", "nara_project"];
    if shipping {
        excludes.extend([
            "nara_asset_authoring",
            "nara_dev_*",
            "fret-compiler",
            "wesl",
            "shader-wesl",
            "dev-agent",
            "ui-source",
            "supervised-play",
        ]);
    }
    if name.ends_with("2d") || name == "headless" {
        excludes.extend([
            "nara_render_3d",
            "nara_physics3d",
            "nara_world_3d",
            "nara_gi_3d",
        ]);
    }
    if name == "headless" {
        excludes.extend(["wgpu", "winit"]);
    }
    let mut targets = vec!["windows", "linux", "macos"];
    if shipping {
        targets.push("wasm32-unknown-unknown");
    }
    json!({"kind":"profile", "name":name,"shipping":shipping,"targets":targets,"includes":includes,
        "excludes":excludes,"default_features":false,
        "target_notes": if !shipping {"Native authoring. Opt into dev-agent separately for session takeover."}
            else if name.starts_with("full-") {"Includes save. Browser WebGPU uses IndexedDB, native builds exclude web-sys."}
            else {"Add a host explicitly for presentation."}})
}

// The owner is the defining crate (or Nara's public wrapper for Bevy types).
const SYMBOLS: &[(&str, &str, &str, &[&str])] = &[
    (
        "App",
        "nara_app",
        "runtime-core",
        &["new", "add_plugins", "add_systems", "world_mut", "run"],
    ),
    (
        "DefaultPlugins",
        "nara",
        "runtime-core",
        &["new", "headless", "offscreen"],
    ),
    (
        "World",
        "nara_ecs",
        "runtime-core",
        &["spawn", "entity_mut"],
    ),
    ("Entity", "nara_ecs", "runtime-core", &[]),
    (
        "Transform",
        "nara_scene_data",
        "runtime-core",
        &["from_translation"],
    ),
    ("GlobalTransform", "nara_scene_data", "runtime-core", &[]),
    ("RenderOrder2d", "nara_scene_data", "runtime-core", &[]),
    (
        "Camera",
        "nara_render_data",
        "render-wgpu",
        &["flat_2d", "pbr_3d", "with_target", "try_with_projection"],
    ),
    (
        "TemporalUpscaler",
        "nara_render_data_3d",
        "render-3d",
        &["validate"],
    ),
    (
        "RenderScalePolicy",
        "nara_render_settings",
        "render-3d",
        &["bounds", "validate"],
    ),
    (
        "UpscalerPreference",
        "nara_render_settings",
        "render-3d",
        &[],
    ),
    ("AdmissionPolicy", "nara_render_settings", "render-3d", &[]),
    ("Flat2dCameraConfig", "nara_render_data", "render-wgpu", &[]),
    ("Pbr3dCameraConfig", "nara_render_data", "render-wgpu", &[]),
    (
        "Sprite",
        "nara_render_2d",
        "runtime-2d",
        &["from_color", "from_image"],
    ),
    ("SpriteMaterial", "nara_render_2d", "runtime-2d", &[]),
    ("ShaderMaterial2d", "nara_render_2d", "runtime-2d", &[]),
    (
        "StandardMaterial",
        "nara_scene_data",
        "render-3d",
        &["matte"],
    ),
    (
        "ShaderMaterial3d",
        "nara_render_3d",
        "render-3d",
        &["from_cooked_parameters"],
    ),
    ("Mesh3d", "nara_scene_data", "render-3d", &["from_mesh"]),
    (
        "MultiMesh3d",
        "nara_render_data_3d",
        "render-3d",
        &[
            "new",
            "from_mesh",
            "with_visible_count",
            "with_cast_shadows",
            "with_receive_shadows",
            "with_displacement_margin",
        ],
    ),
    ("DirectionalLight", "nara_scene_data", "render-3d", &[]),
    ("PointLight", "nara_scene_data", "render-3d", &[]),
    ("SpotLight", "nara_scene_data", "render-3d", &[]),
    (
        "CustomPostProcess",
        "nara_post_process",
        "render-wgpu",
        &["new"],
    ),
    ("Ui", "nara_ui", "runtime-ui", &["document", "surface_mode"]),
    (
        "WorldUi3d",
        "nara_render_data_3d",
        "scene-3d,runtime-ui",
        &["from_document"],
    ),
    ("UiBindable", "nara_ui", "runtime-ui", &[]),
    ("UiActionEvent", "nara_ui", "runtime-ui", &[]),
    ("AudioPlugin", "nara_audio", "audio", &[]),
    ("ActionId", "nara_input", "runtime-input", &[]),
    ("ActionMap", "nara_input", "runtime-input", &[]),
    ("FixedActionState", "nara_input", "runtime-input", &[]),
    (
        "FixedInputReplay",
        "nara_input",
        "replay",
        &["start_recording", "finish_recording", "start_playback"],
    ),
    ("RigidBody2d", "nara_physics2d", "physics-2d", &[]),
    ("RigidBody3d", "nara_scene_data", "physics-3d", &[]),
    ("SavePlugin", "nara_save", "save", &[]),
];

pub(super) fn items(topic: FindTopic) -> Vec<Value> {
    let mut items = Vec::new();
    if topic == FindTopic::Api {
        items.extend(
            PROFILES
                .iter()
                .map(|(name, includes)| profile(name, includes)),
        );
    }
    for &(name, owner, feature, methods) in SYMBOLS {
        let mut item = json!({"kind":"symbol","name":name,"owner":owner,"feature":feature,
            "path":format!("nara::prelude::{name}"),"methods":methods});
        if name == "DefaultPlugins" {
            item["note"] = json!(
                "Use headless() for simulation, offscreen() for image targets and new(title) with desktop-winit and render-wgpu for a window."
            );
        }
        if name == "Ui" {
            item["note"] = json!(
                "Enable scene-3d (nara_ui/world-ui) alongside runtime-ui for ECS WorldUi3d and Ui::world_ui_id."
            );
        }
        if name == "MultiMesh3d" {
            item["render_setters"] = json!([
                "with_cast_shadows",
                "with_receive_shadows",
                "with_displacement_margin"
            ]);
        }
        items.push(item);
    }
    items
}
