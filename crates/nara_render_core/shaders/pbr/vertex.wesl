import package::core::math::{unit};
import package::pbr::bindings::{
    REFLECTED_SKIN, REFLECTED_TRANSFORM, Vertex, draws, instance_draws, shadow_camera, view,
};
import package::pbr::morph::morph_vertex;
import package::pbr::skin::{skin};

struct Varyings {
    @invariant @builtin(position) position: vec4<f32>,
    @location(0) world: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) tangent: vec4<f32>,
    @location(3) uv0: vec2<f32>,
    @location(4) uv1: vec2<f32>,
    @location(5) color: vec4<f32>,
    @location(6) @interpolate(flat) draw_index: u32,
};

@vertex
fn vs_mesh(base: Vertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> Varyings {
    return mesh_varyings(base, vertex_index, instance);
}

fn mesh_varyings(base: Vertex, vertex_index: u32, instance: u32) -> Varyings {
    let draw_index = instance_draws[instance];
    let draw = draws[draw_index];
    let vertex = morph_vertex(base, vertex_index, draw.morph, true);
    let pose = skin(vertex, draw);
    let local = pose * vec4(vertex.position, 1.0);
    let world = draw.world_from_local * vec4(local.xyz, 1.0);
    let tangent = draw.world_from_local * pose * vec4(vertex.tangent.xyz, 0.0);
    // Cofactors follow the deformed triangle winding. Compensate for the pipeline's
    // front-face flip when the draw shares one reflected pose, then orient per fragment.
    let a = cross(pose[1].xyz, pose[2].xyz);
    let b = cross(pose[2].xyz, pose[0].xyz);
    let c = cross(pose[0].xyz, pose[1].xyz);
    let skin_sign = select(1.0, -1.0, (draw.flags & REFLECTED_SKIN) != 0u);
    let local_normal = (mat3x3(a, b, c) * vertex.normal) * skin_sign;
    let normal = draw.normal_from_local * vec4(local_normal, 0.0);
    let world_sign = select(1.0, -1.0, (draw.flags & REFLECTED_TRANSFORM) != 0u);
    return Varyings(
        view.world_to_clip * world, world.xyz, unit(normal.xyz, vec3(0.0)),
        vec4(unit(tangent.xyz, vec3(0.0)), vertex.tangent.w * world_sign * skin_sign),
        vertex.uv0, vertex.uv1, vertex.color, draw_index,
    );
}

struct ShadowVertex {
    @builtin(position) position: vec4<f32>,
    @location(0) uv0: vec2<f32>,
    @location(1) uv1: vec2<f32>,
    @location(2) alpha: f32,
    @location(3) @interpolate(flat) draw_index: u32,
};

@vertex
fn vs_shadow(base: Vertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> ShadowVertex {
    let draw = draws[instance];
    let vertex = morph_vertex(base, vertex_index, draw.morph, false);
    let local = skin(vertex, draw) * vec4(vertex.position, 1.0);
    let world = draw.world_from_local * vec4(local.xyz, 1.0);
    return ShadowVertex(shadow_camera * world, vertex.uv0, vertex.uv1, vertex.color.a, instance);
}
