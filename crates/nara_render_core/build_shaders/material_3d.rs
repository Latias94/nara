use nara_shader_build::build::{BuiltinCapabilities, BuiltinShader, HookMetadata};

const PBR_HOOKS: [&str; 3] = ["vertex_displace", "surface_override", "lighting_custom"];

pub(super) const SHADERS: &[BuiltinShader] = &[
    BuiltinShader {
        name: "PBR",
        entry: "pbr::mesh",
        hooks: &[],
        hook_metadata: HookMetadata::None,
        features: &[
            ("PBR_FULL", true),
            ("PBR_LIT", true),
            ("CUSTOM_MATERIAL", false),
            ("PBR_TRANSMISSION", false),
        ],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "PBR_TRANSMISSION",
        entry: "pbr::mesh",
        hooks: &[],
        hook_metadata: HookMetadata::None,
        features: &[
            ("PBR_FULL", true),
            ("PBR_LIT", true),
            ("CUSTOM_MATERIAL", false),
            ("PBR_TRANSMISSION", true),
        ],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "PBR_MATERIAL_FULL",
        entry: "pbr::mesh",
        hooks: &PBR_HOOKS,
        hook_metadata: HookMetadata::ReservedNamesAndDefaults,
        features: &[
            ("PBR_FULL", true),
            ("PBR_LIT", true),
            ("CUSTOM_MATERIAL", true),
            ("PBR_TRANSMISSION", false),
        ],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "PBR_MATERIAL_LEAN",
        entry: "pbr::mesh",
        hooks: &PBR_HOOKS,
        hook_metadata: HookMetadata::ReservedNames,
        features: &[
            ("PBR_FULL", false),
            ("PBR_LIT", true),
            ("CUSTOM_MATERIAL", true),
            ("PBR_TRANSMISSION", false),
        ],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "PBR_MATERIAL_UNLIT",
        entry: "pbr::mesh",
        hooks: &PBR_HOOKS,
        hook_metadata: HookMetadata::ReservedNames,
        features: &[
            ("PBR_FULL", false),
            ("PBR_LIT", false),
            ("CUSTOM_MATERIAL", true),
            ("PBR_TRANSMISSION", false),
        ],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "PBR_FALLBACK_FULL",
        entry: "pbr::mesh",
        hooks: &[],
        hook_metadata: HookMetadata::None,
        features: &[
            ("PBR_FULL", true),
            ("PBR_LIT", true),
            ("CUSTOM_MATERIAL", true),
            ("PBR_TRANSMISSION", false),
        ],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "PBR_FALLBACK_LEAN",
        entry: "pbr::mesh",
        hooks: &[],
        hook_metadata: HookMetadata::None,
        features: &[
            ("PBR_FULL", false),
            ("PBR_LIT", true),
            ("CUSTOM_MATERIAL", true),
            ("PBR_TRANSMISSION", false),
        ],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "PBR_FALLBACK_UNLIT",
        entry: "pbr::mesh",
        hooks: &[],
        hook_metadata: HookMetadata::None,
        features: &[
            ("PBR_FULL", false),
            ("PBR_LIT", false),
            ("CUSTOM_MATERIAL", true),
            ("PBR_TRANSMISSION", false),
        ],
        capabilities: BuiltinCapabilities::Default,
    },
];
