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
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("FFT_OCEAN_3D", "world3d::fft_ocean")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("CLOUDS_NOISE_3D", "world3d::clouds_noise")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("CLOUDS_3D", "world3d::clouds")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("GODRAYS_3D", "world3d::godrays")
    },
];
