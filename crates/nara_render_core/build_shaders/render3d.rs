use super::{BuiltinCapabilities, BuiltinShader, PBR_HOOKS};

pub(super) const SHADERS: &[BuiltinShader] = &[
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("PBR_PACK_LAYER", "pbr::pack_layer")
    },
    BuiltinShader {
        name: "PBR",
        entry: "pbr::mesh",
        hooks: &[],
        features: &[
            ("PBR_FULL", true),
            ("PBR_LIT", true),
            ("CUSTOM_MATERIAL", false),
        ],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "PBR_MATERIAL_FULL",
        entry: "pbr::mesh",
        hooks: &PBR_HOOKS,
        features: &[
            ("PBR_FULL", true),
            ("PBR_LIT", true),
            ("CUSTOM_MATERIAL", true),
        ],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "PBR_MATERIAL_LEAN",
        entry: "pbr::mesh",
        hooks: &PBR_HOOKS,
        features: &[
            ("PBR_FULL", false),
            ("PBR_LIT", true),
            ("CUSTOM_MATERIAL", true),
        ],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "PBR_MATERIAL_UNLIT",
        entry: "pbr::mesh",
        hooks: &PBR_HOOKS,
        features: &[
            ("PBR_FULL", false),
            ("PBR_LIT", false),
            ("CUSTOM_MATERIAL", true),
        ],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "PBR_FALLBACK_FULL",
        entry: "pbr::mesh",
        hooks: &[],
        features: &[
            ("PBR_FULL", true),
            ("PBR_LIT", true),
            ("CUSTOM_MATERIAL", true),
        ],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "PBR_FALLBACK_LEAN",
        entry: "pbr::mesh",
        hooks: &[],
        features: &[
            ("PBR_FULL", false),
            ("PBR_LIT", true),
            ("CUSTOM_MATERIAL", true),
        ],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "PBR_FALLBACK_UNLIT",
        entry: "pbr::mesh",
        hooks: &[],
        features: &[
            ("PBR_FULL", false),
            ("PBR_LIT", false),
            ("CUSTOM_MATERIAL", true),
        ],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "IBL_BAKE",
        entry: "pbr::ibl_bake",
        hooks: &[],
        features: &[("ATMOSPHERIC_IBL", false)],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "IBL_ATMOSPHERIC_PROJECT",
        entry: "pbr::ibl_bake",
        hooks: &[],
        features: &[("ATMOSPHERIC_IBL", true)],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "ATMOSPHERIC_SKY",
        entry: "pbr::sky",
        hooks: &[],
        features: &[
            ("PBR_FULL", false),
            ("PBR_LIT", false),
            ("CUSTOM_MATERIAL", true),
        ],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader::stock("MSAA_DEPTH", "pbr::msaa"),
    BuiltinShader::stock("PBR_HIZ", "pbr::hiz"),
    BuiltinShader::stock("PBR_CULL", "pbr::cull"),
    BuiltinShader::stock("GTAO", "pbr::gtao"),
    BuiltinShader {
        name: "PBR_VFX",
        entry: "pbr::vfx",
        hooks: &[],
        features: &[("VFX_MSAA", false)],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "PBR_VFX_MSAA",
        entry: "pbr::vfx",
        hooks: &[],
        features: &[("VFX_MSAA", true)],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "DECALS",
        entry: "pbr::decals",
        hooks: &[],
        features: &[("DECAL_MSAA", false)],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "DECALS_MSAA",
        entry: "pbr::decals",
        hooks: &[],
        features: &[("DECAL_MSAA", true)],
        capabilities: BuiltinCapabilities::Default,
    },
];
