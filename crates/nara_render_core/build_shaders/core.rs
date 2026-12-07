use super::BuiltinShader;

pub(super) const SHADERS: &[BuiltinShader] = &[
    BuiltinShader::stock("CANVAS", "post::canvas"),
    BuiltinShader::stock("POST_PROCESS", "post::composite"),
    BuiltinShader::stock("POST_EFFECTS", "post::effects"),
    BuiltinShader::stock("DEBUG_LINES", "core::debug_lines"),
    BuiltinShader::stock("EDITOR_GIZMO", "core::editor_gizmo"),
    BuiltinShader::stock("EDITOR_GIZMO_3D", "core::editor_gizmo_3d"),
];
