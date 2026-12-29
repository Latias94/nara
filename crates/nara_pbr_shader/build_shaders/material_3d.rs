use nara_shader_build::build::{BuiltinCapabilities, BuiltinShader, HookMetadata};

const HOOK_NAMES: &[&str] = &[
    "vertex_displace",
    "surface_override",
    "direct_light_custom",
    "indirect_light_custom",
    "lighting_custom",
    "shadow_coverage",
];
// Only coverage variants declare the final hook. Preserve the other Cook bases byte for byte.
const BASE_HOOKS: &[&str] = HOOK_NAMES.split_at(HOOK_NAMES.len() - 1).0;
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
) -> [(&'static str, bool); 12] {
    [
        ("PBR_FULL", full),
        ("PBR_LIT", lit),
        ("CUSTOM_MATERIAL", custom),
        ("MATERIAL_HOOKS", hooks),
        ("PBR_TRANSMISSION", transmission),
        ("VIEW_CLOUD_SHADOW", cloud),
        ("VIEW_WIND_FIELD", wind),
        ("COOK_MATERIAL_ABI", cooked),
        ("DIRECT_LIGHT_HOOK", hooks),
        ("INDIRECT_LIGHT_HOOK", hooks),
        ("CUSTOM_SHADOW_COVERAGE", false),
        ("BINDLESS_MATERIALS", false),
    ]
}

const fn bindless(cloud: bool) -> [(&'static str, bool); 12] {
    let mut flags = features(LEAN, STOCK, false, sparse(cloud, false));
    flags[11].1 = true;
    flags
}

const fn coverage(mut flags: [(&'static str, bool); 12]) -> [(&'static str, bool); 12] {
    flags[10].1 = true;
    flags
}

const fn lit_view(
    tier: [bool; 2],
    view: [bool; 3],
    transmission: bool,
    direct: bool,
    indirect: bool,
) -> [(&'static str, bool); 12] {
    let mut flags = features(tier, HOOKS, transmission, view);
    flags[8].1 = direct;
    flags[9].1 = indirect;
    flags
}

const fn mesh(
    name: &'static str,
    features: &'static [(&'static str, bool)],
    hook_metadata: HookMetadata,
) -> BuiltinShader {
    BuiltinShader {
        name,
        entry: "pbr::mesh",
        hooks: if features[10].1 {
            HOOK_NAMES
        } else if features[3].1 {
            BASE_HOOKS
        } else {
            &[]
        },
        hook_metadata,
        features,
        capabilities: BuiltinCapabilities::Default,
    }
}

const fn mtoon_features(cloud: bool, outline: bool) -> [(&'static str, bool); 13] {
    [
        ("PBR_FULL", false),
        ("PBR_LIT", true),
        ("CUSTOM_MATERIAL", true),
        ("MATERIAL_HOOKS", false),
        ("PBR_TRANSMISSION", false),
        ("VIEW_CLOUD_SHADOW", cloud),
        ("VIEW_WIND_FIELD", false),
        ("COOK_MATERIAL_ABI", false),
        ("DIRECT_LIGHT_HOOK", false),
        ("INDIRECT_LIGHT_HOOK", false),
        ("CUSTOM_SHADOW_COVERAGE", false),
        ("BINDLESS_MATERIALS", false),
        ("MTOON_OUTLINE", outline),
    ]
}

const fn mtoon_shader(
    name: &'static str,
    features: &'static [(&'static str, bool)],
) -> BuiltinShader {
    BuiltinShader {
        name,
        entry: "mtoon::mesh",
        hooks: &[],
        hook_metadata: HookMetadata::None,
        features,
        capabilities: BuiltinCapabilities::Default,
    }
}

use HookMetadata::{None, ReservedNames, ReservedNamesAndDefaults};

pub(super) const SHADERS: &[BuiltinShader] = &[
    BuiltinShader::stock("OIT_COMPOSITE", "pbr::oit_composite"),
    mtoon_shader("MTOON", &mtoon_features(true, false)),
    mtoon_shader("MTOON_NO_CLOUD", &mtoon_features(false, false)),
    mtoon_shader("MTOON_OUTLINE", &mtoon_features(true, true)),
    mtoon_shader("MTOON_OUTLINE_NO_CLOUD", &mtoon_features(false, true)),
    BuiltinShader {
        capabilities: BuiltinCapabilities::BindlessArrays,
        ..mesh("PBR_LEAN_BINDLESS", &bindless(true), None)
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::BindlessArrays,
        ..mesh("PBR_LEAN_BINDLESS_NO_CLOUD", &bindless(false), None)
    },
    mesh(
        "PBR_LEAN",
        &features(LEAN, STOCK, false, sparse(true, false)),
        None,
    ),
    mesh(
        "PBR_LEAN_NO_CLOUD",
        &features(LEAN, STOCK, false, sparse(false, false)),
        None,
    ),
    mesh(
        "PBR",
        &features(FULL, STOCK, false, sparse(true, false)),
        None,
    ),
    mesh(
        "PBR_TRANSMISSION",
        &features(FULL, STOCK, true, sparse(true, false)),
        None,
    ),
    mesh(
        "PBR_MATERIAL_FULL",
        &features(FULL, HOOKS, false, COOKED),
        ReservedNamesAndDefaults,
    ),
    mesh(
        "PBR_MATERIAL_FULL_SCENE",
        &features(FULL, HOOKS, true, COOKED),
        ReservedNames,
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
        "PBR_MATERIAL_FULL_COVERAGE",
        &coverage(features(FULL, HOOKS, false, COOKED)),
        ReservedNames,
    ),
    mesh(
        "PBR_MATERIAL_FULL_SCENE_COVERAGE",
        &coverage(features(FULL, HOOKS, true, COOKED)),
        ReservedNames,
    ),
    mesh(
        "PBR_MATERIAL_LEAN_COVERAGE",
        &coverage(features(LEAN, HOOKS, false, COOKED)),
        ReservedNames,
    ),
    mesh(
        "PBR_MATERIAL_UNLIT_COVERAGE",
        &coverage(features(UNLIT, HOOKS, false, COOKED)),
        ReservedNames,
    ),
    mesh(
        "PBR_FALLBACK_FULL",
        &features(FULL, FALLBACK, false, sparse(true, false)),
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
        "PBR_VIEW_UNLIT",
        &features(UNLIT, HOOKS, false, sparse(false, false)),
        None,
    ),
    mesh(
        "PBR_VIEW_UNLIT_WIND",
        &features(UNLIT, HOOKS, false, sparse(false, true)),
        None,
    ),
    mesh(
        "PBR_VIEW_UNLIT_COVERAGE",
        &coverage(features(UNLIT, HOOKS, false, sparse(false, false))),
        None,
    ),
    mesh(
        "PBR_VIEW_UNLIT_WIND_COVERAGE",
        &coverage(features(UNLIT, HOOKS, false, sparse(false, true))),
        None,
    ),
];

macro_rules! lit_view_variants {
    ($name:literal, $tier:ident, $cloud:literal, $wind:literal $(, $transmission:literal)?) => {{
        const VIEW: [bool; 3] = sparse($cloud, $wind);
        const TRANSMISSION: bool = false $(|| $transmission)?;
        [
            mesh(
                concat!($name, "_STOCK_LIGHTING"),
                &lit_view($tier, VIEW, TRANSMISSION, false, false),
                None,
            ),
            mesh(
                concat!($name, "_DIRECT_LIGHT"),
                &lit_view($tier, VIEW, TRANSMISSION, true, false),
                None,
            ),
            mesh(
                concat!($name, "_INDIRECT_LIGHT"),
                &lit_view($tier, VIEW, TRANSMISSION, false, true),
                None,
            ),
            mesh($name, &lit_view($tier, VIEW, TRANSMISSION, true, true), None),
            mesh(
                concat!($name, "_STOCK_LIGHTING_COVERAGE"),
                &coverage(lit_view($tier, VIEW, TRANSMISSION, false, false)),
                None,
            ),
            mesh(
                concat!($name, "_DIRECT_LIGHT_COVERAGE"),
                &coverage(lit_view($tier, VIEW, TRANSMISSION, true, false)),
                None,
            ),
            mesh(
                concat!($name, "_INDIRECT_LIGHT_COVERAGE"),
                &coverage(lit_view($tier, VIEW, TRANSMISSION, false, true)),
                None,
            ),
            mesh(
                concat!($name, "_COVERAGE"),
                &coverage(lit_view($tier, VIEW, TRANSMISSION, true, true)),
                None,
            ),
        ]
    }};
}

pub(super) const LIT_VIEW_VARIANTS: &[[BuiltinShader; 8]] = &[
    lit_view_variants!("PBR_VIEW_FULL", FULL, false, false),
    lit_view_variants!("PBR_VIEW_FULL_CLOUD", FULL, true, false),
    lit_view_variants!("PBR_VIEW_FULL_WIND", FULL, false, true),
    lit_view_variants!("PBR_VIEW_FULL_CLOUD_WIND", FULL, true, true),
    lit_view_variants!("PBR_VIEW_FULL_SCENE", FULL, false, false, true),
    lit_view_variants!("PBR_VIEW_FULL_CLOUD_SCENE", FULL, true, false, true),
    lit_view_variants!("PBR_VIEW_FULL_WIND_SCENE", FULL, false, true, true),
    lit_view_variants!("PBR_VIEW_FULL_CLOUD_WIND_SCENE", FULL, true, true, true),
    lit_view_variants!("PBR_VIEW_LEAN_CLOUD", LEAN, true, false),
    lit_view_variants!("PBR_VIEW_LEAN_CLOUD_WIND", LEAN, true, true),
    lit_view_variants!("PBR_VIEW_LEAN", LEAN, false, false),
    lit_view_variants!("PBR_VIEW_LEAN_WIND", LEAN, false, true),
];

// Derive dispatch from the exact flags passed to WESL. Missing arms fail exhaustiveness checks.
pub(super) fn write_view_selector(
    out: &std::path::Path,
    specs: &[BuiltinShader],
) -> std::io::Result<()> {
    use std::io::Write;

    let mut file = std::fs::File::create(out.join("view_selector.rs"))?;
    writeln!(
        file,
        "fn view_shader(key: ViewKey) -> &'static str {{ match key {{"
    )?;
    let mut cases = Vec::new();
    for spec in specs.iter().filter(|s| s.name.starts_with("PBR_VIEW_")) {
        let flag = |key: &str| {
            spec.features
                .iter()
                .find(|&&(name, _)| name == key)
                .expect("missing PBR feature")
                .1
        };
        let full = flag("PBR_FULL");
        let lit = flag("PBR_LIT");
        let tier = match (full, lit) {
            (true, true) => "FullPbr",
            (false, true) => "LeanPbr",
            (false, false) => "UnlitCustom",
            (true, false) => unreachable!("invalid PBR tier"),
        };
        let cloud = flag("VIEW_CLOUD_SHADOW");
        let wind = flag("VIEW_WIND_FIELD");
        let scene = flag("PBR_TRANSMISSION");
        let direct = flag("DIRECT_LIGHT_HOOK");
        let indirect = flag("INDIRECT_LIGHT_HOOK");
        let coverage = flag("CUSTOM_SHADOW_COVERAGE");
        let key = format!(
            "MaterialLayoutTier::{tier}, {cloud}, {wind}, {scene}, {direct}, {indirect}, {coverage}"
        );
        let pattern = if !lit {
            format!("MaterialLayoutTier::{tier}, _, {wind}, _, _, _, {coverage}")
        } else if !full {
            format!(
                "MaterialLayoutTier::{tier}, {cloud}, {wind}, _, {direct}, {indirect}, {coverage}"
            )
        } else {
            key.clone()
        };
        writeln!(file, "({pattern}) => crate::builtin::{}(),", spec.name)?;
        cases.push(format!("(({key}), {:?}),", spec.name));
    }
    writeln!(
        file,
        "(MaterialLayoutTier::MToon, true, _, _, _, _, _) => crate::builtin::MTOON(),"
    )?;
    writeln!(
        file,
        "(MaterialLayoutTier::MToon, false, _, _, _, _, _) => crate::builtin::MTOON_NO_CLOUD(),"
    )?;
    writeln!(file, "}} }}")?;
    writeln!(
        file,
        "#[cfg(test)] const VIEW_CASES: &[(ViewKey, &str)] = &["
    )?;
    for case in cases {
        writeln!(file, "{case}")?;
    }
    writeln!(file, "];")
}
