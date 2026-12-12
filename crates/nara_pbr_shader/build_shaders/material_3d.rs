use nara_shader_build::build::{BuiltinCapabilities, BuiltinShader, HookMetadata};

const HOOK_NAMES: &[&str] = &["vertex_displace", "surface_override", "lighting_custom"];
const FULL: [bool; 2] = [true, true];
const LEAN: [bool; 2] = [false, true];
const UNLIT: [bool; 2] = [false, false];
const STOCK: [bool; 2] = [false, false];
const HOOKS: [bool; 2] = [true, true];
const FALLBACK: [bool; 2] = [true, false];
// NM3S v1 and the PSO manifest hash the exact Cook base. Its wind declarations use group 1.
const COOKED: [bool; 3] = [true, false, true];

const fn sparse(cloud: bool, wind: bool) -> [bool; 3] {
    [cloud, wind, false]
}

const fn features(
    [full, lit]: [bool; 2],
    [custom, hooks]: [bool; 2],
    transmission: bool,
    [cloud, wind, cooked]: [bool; 3],
) -> [(&'static str, bool); 8] {
    [
        ("PBR_FULL", full),
        ("PBR_LIT", lit),
        ("CUSTOM_MATERIAL", custom),
        ("MATERIAL_HOOKS", hooks),
        ("PBR_TRANSMISSION", transmission),
        ("VIEW_CLOUD_SHADOW", cloud),
        ("VIEW_WIND_FIELD", wind),
        ("COOK_MATERIAL_ABI", cooked),
    ]
}

const fn mesh(
    name: &'static str,
    features: &'static [(&'static str, bool)],
    hook_metadata: HookMetadata,
) -> BuiltinShader {
    BuiltinShader {
        name,
        entry: "pbr::mesh",
        hooks: if features[3].1 { HOOK_NAMES } else { &[] },
        hook_metadata,
        features,
        capabilities: BuiltinCapabilities::Default,
    }
}

use HookMetadata::{None, ReservedNames, ReservedNamesAndDefaults};

pub(super) const SHADERS: &[BuiltinShader] = &[
    mesh("PBR", &features(FULL, STOCK, false, COOKED), None),
    mesh(
        "PBR_TRANSMISSION",
        &features(FULL, STOCK, true, COOKED),
        None,
    ),
    mesh(
        "PBR_MATERIAL_FULL",
        &features(FULL, HOOKS, false, COOKED),
        ReservedNamesAndDefaults,
    ),
    mesh(
        "PBR_MATERIAL_LEAN",
        &features(LEAN, HOOKS, false, COOKED),
        ReservedNames,
    ),
    mesh(
        "PBR_MATERIAL_UNLIT",
        &features(UNLIT, HOOKS, false, COOKED),
        ReservedNames,
    ),
    mesh(
        "PBR_FALLBACK_FULL",
        &features(FULL, FALLBACK, false, COOKED),
        None,
    ),
    mesh(
        "PBR_FALLBACK_LEAN",
        &features(LEAN, FALLBACK, false, COOKED),
        None,
    ),
    mesh(
        "PBR_FALLBACK_UNLIT",
        &features(UNLIT, FALLBACK, false, COOKED),
        None,
    ),
    mesh(
        "PBR_NO_CLOUD",
        &features(FULL, STOCK, false, sparse(false, false)),
        None,
    ),
    mesh(
        "PBR_TRANSMISSION_NO_CLOUD",
        &features(FULL, STOCK, true, sparse(false, false)),
        None,
    ),
    mesh(
        "PBR_FALLBACK_FULL_NO_CLOUD",
        &features(FULL, FALLBACK, false, sparse(false, false)),
        None,
    ),
    mesh(
        "PBR_VIEW_FULL",
        &features(FULL, HOOKS, false, sparse(false, false)),
        None,
    ),
    mesh(
        "PBR_VIEW_FULL_CLOUD",
        &features(FULL, HOOKS, false, sparse(true, false)),
        None,
    ),
    mesh(
        "PBR_VIEW_FULL_WIND",
        &features(FULL, HOOKS, false, sparse(false, true)),
        None,
    ),
    mesh(
        "PBR_VIEW_FULL_CLOUD_WIND",
        &features(FULL, HOOKS, false, sparse(true, true)),
        None,
    ),
    mesh(
        "PBR_VIEW_LEAN",
        &features(LEAN, HOOKS, false, sparse(false, false)),
        None,
    ),
    mesh(
        "PBR_VIEW_LEAN_WIND",
        &features(LEAN, HOOKS, false, sparse(false, true)),
        None,
    ),
    mesh(
        "PBR_VIEW_UNLIT",
        &features(UNLIT, HOOKS, false, sparse(false, false)),
        None,
    ),
    mesh(
        "PBR_VIEW_UNLIT_WIND",
        &features(UNLIT, HOOKS, false, sparse(false, true)),
        None,
    ),
];
