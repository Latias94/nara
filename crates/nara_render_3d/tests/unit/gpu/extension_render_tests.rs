#![allow(dead_code, unused_imports)]

use super::readback as common;
include!("../../common/extensions.rs");

#[path = "extension_render_tests/private_audit.rs"]
mod private_audit;
#[path = "extension_render_tests/private_scale.rs"]
mod private_scale;
#[path = "extension_render_tests/pso.rs"]
mod pso;
#[path = "extension_render_tests/scene_color_graph.rs"]
mod scene_color_graph;

#[test]
fn target_only_planning_extracts_material_edits_at_the_same_world_tick() {
    use nara_render_core::gpu::RenderViewPass;

    use super::material::Alpha;

    let mut world = scene_world();
    let image = image_target(32, 32);
    let camera = world.spawn(Camera3d::default()).id();
    let entity = spawn_quad(
        &mut world,
        Vec2::ONE,
        Vec3::NEG_Z * 3.0,
        unlit(Color::WHITE, MaterialAlphaMode::Opaque),
    );
    propagate_scene(&mut world);
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    let mut pass = Gpu3dPass::default();

    pass.prepare(&world, &packet);
    pass.begin_frame();
    pass.prepare(&world, &packet);
    let alpha = |pass: &Gpu3dPass| {
        let instances = &pass.scene.instances;
        instances.materials.get(instances.draws[0].material).alpha
    };
    assert!(alpha(&pass) == Alpha::Opaque);

    let tick = world.read_change_tick();
    world
        .entity_mut(entity)
        .insert(unlit(Color::WHITE, MaterialAlphaMode::Mask { cutoff: 0.5 }));
    assert_eq!(world.read_change_tick(), tick);
    pass.prepare(&world, &packet);
    assert!(alpha(&pass) == Alpha::Mask);
}
