#[cfg(feature = "runtime")]
mod camera_extraction;
#[cfg(feature = "animation")]
mod clip;
#[cfg(feature = "sprite-render")]
mod ergonomics;
#[cfg(feature = "shader-reflect")]
mod generation_workflow;
#[cfg(feature = "sprite-source-hydration")]
mod material_animation;
#[cfg(feature = "material")]
mod material_declaration;
#[cfg(feature = "sprites")]
mod mesh2d;
#[cfg(feature = "sprites")]
mod mesh2d_and_cached_shapes;
#[cfg(all(
    feature = "wgpu",
    feature = "sprite-render",
    not(target_family = "wasm")
))]
mod multimesh_and_canvas_group;
#[cfg(all(
    feature = "sprite-render",
    feature = "wgpu",
    not(target_family = "wasm")
))]
mod normal_map_lighting;
#[cfg(feature = "sprites")]
mod particles;
#[cfg(all(
    feature = "material-authoring",
    feature = "runtime",
    feature = "shader-wesl",
    any(unix, windows)
))]
mod project_material_reload;
#[cfg(any(feature = "sprite-render", feature = "sprite-source-hydration"))]
mod runtime_sprite_assets;
#[cfg(all(
    feature = "sprite-render",
    feature = "wgpu",
    not(target_family = "wasm")
))]
// Keep the native deforming-geometry probes in the shared nextest GPU group.
#[path = "."]
mod skeleton2d_and_gpu_particles {
    mod dynamic_mesh2d;
    // Keep the file-backed module's name so Rust resolves its child fixtures.
    #[expect(
        clippy::module_inception,
        reason = "nextest groups the native probes by prefix"
    )]
    mod skeleton2d_and_gpu_particles;
    mod spine2d;
}
#[cfg(feature = "sprite-render")]
mod spatial_presentation;
#[cfg(feature = "animation")]
mod sprite_animation;
#[cfg(feature = "sprite-source-hydration")]
mod sprite_property_animation;
#[cfg(feature = "sprite-render")]
mod sprite_render;
