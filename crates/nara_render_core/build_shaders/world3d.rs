use super::{BuiltinCapabilities, BuiltinShader};

pub(super) const SHADERS: &[BuiltinShader] = &[
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("FOLIAGE_CULL_3D", "world3d::foliage_cull")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("FOLIAGE_3D", "world3d::foliage")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("TERRAIN_3D", "world3d::terrain")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("WATER_3D", "world3d::water")
    },
];
