use super::{BuiltinCapabilities, BuiltinShader};

pub(super) const SHADERS: &[BuiltinShader] = &[
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("TERRAIN_3D", "world3d::terrain")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("WATER_3D", "world3d::water")
    },
];
