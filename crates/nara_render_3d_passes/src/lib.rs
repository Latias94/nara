//! Stock 3D GPU passes and resources for the renderer's ordered views.

pub mod auto_exposure;
pub mod bindings;
pub mod gtao;
pub mod material;
pub mod oit;
pub mod reflections;
pub mod screen_lighting;
pub mod selection;

mod binding_budget;
mod reflection_probe;
pub use binding_budget::assert_webgpu_core_layout;
pub use reflection_probe::ReflectionProbe3d;

mod shader {
    pub(crate) mod builtin {
        include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
    }

    #[cfg(test)]
    #[test]
    fn builtin_float_literals_fit_f32() {
        for (name, wgsl) in builtin::all_builtins() {
            nara_shader_build::assert_wgsl_float_literals_fit_f32(name, wgsl);
        }
    }
}
