import package::core::math::unit;
import package::pbr::bindings::{
    surfaces,
    coat_normal_image, coat_normal_sampler, sheen_image, sheen_sampler,
};
import package::pbr::fragment::{MaterialGradients, mapped_normal, material_coordinates, sample_material, sample_scalar_map};
import package::pbr::charlie::{CharlieSmith, charlie_distribution, charlie_projected_visibility};
import package::pbr::vertex::Varyings;
import package::pbr::numeric::{finite_rgb, finite_scalar, surface_normal, surface_roughness};

struct CoatLayer {
    amount: f32,
    roughness: f32,
    normal: vec3f,
};

fn coat_layer(input: Varyings, surface_index: u32, g: MaterialGradients, front: bool, n: vec3f) -> CoatLayer {
    var coat = CoatLayer(0.0, 0.0, n);
    if surfaces[surface_index].coat.x > 0.0 {
        coat.amount = surfaces[surface_index].coat.x * sample_scalar_map(surfaces[surface_index].layer_sources[0], material_coordinates(input, surface_index, g, 5u));
        coat.amount = saturate(finite_scalar(coat.amount, 0.0));
        coat.roughness = surface_roughness(surfaces[surface_index].coat.y * sample_scalar_map(surfaces[surface_index].layer_sources[1], material_coordinates(input, surface_index, g, 6u)));
        coat.normal = surface_normal(mapped_normal(input, surface_index, g, front, n, 7u, finite_scalar(surfaces[surface_index].coat.z, 1.0), coat_normal_image, coat_normal_sampler), n);
    }
    return coat;
}

struct SheenLayer {
    color: vec3f,
    roughness: f32,
};

fn sheen_layer(input: Varyings, surface_index: u32, g: MaterialGradients) -> SheenLayer {
    var sheen = SheenLayer(vec3f(0.0), 0.0);
    if any(surfaces[surface_index].sheen.rgb > vec3f(0.0)) {
        sheen.color = surfaces[surface_index].sheen.rgb * sample_material(
            sheen_image, sheen_sampler, material_coordinates(input, surface_index, g, 8u),
        ).rgb;
        sheen.color = saturate(finite_rgb(sheen.color, vec3f(0.0)));
        sheen.roughness = clamp(finite_scalar(surfaces[surface_index].sheen.w * sample_scalar_map(surfaces[surface_index].layer_sources[2], material_coordinates(input, surface_index, g, 9u)), 1.0), 0.07, 1.0);
    }
    return sheen;
}

fn direct_sheen(
    layer: SheenLayer, n: vec3f, v: vec3f, l: vec3f, cosines: vec2f, view_lambda: f32, smith: CharlieSmith,
) -> vec3f {
    let h = unit(v + l, n);
    let no_h = clamp(dot(n, h), 0.0, 1.0);
    let inv_alpha = 1.0 / (layer.roughness * layer.roughness);
    let distribution = charlie_distribution(no_h, inv_alpha);
    let projected_visibility = charlie_projected_visibility(cosines.x, cosines.y, view_lambda, smith);
    return layer.color * (distribution * projected_visibility);
}
