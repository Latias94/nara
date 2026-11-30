import package::core::math::unit;
import package::pbr::bindings::{
    SurfaceData, coat_image, coat_sampler, coat_rough_image, coat_rough_sampler,
    coat_normal_image, coat_normal_sampler, sheen_image, sheen_sampler,
    sheen_rough_image, sheen_rough_sampler,
};
import package::pbr::fragment::{MaterialGradients, mapped_normal, material_coordinates, sample_material};
import package::pbr::charlie::{CharlieSmith, charlie_distribution, charlie_projected_visibility};
import package::pbr::vertex::Varyings;

struct CoatLayer {
    amount: f32,
    roughness: f32,
    normal: vec3f,
};

fn coat_layer(input: Varyings, surface: SurfaceData, g: MaterialGradients, front: bool, n: vec3f) -> CoatLayer {
    var coat = CoatLayer(0.0, 0.0, n);
    if surface.coat.x > 0.0 {
        coat.amount = surface.coat.x * sample_material(
            coat_image, coat_sampler, material_coordinates(input, surface, g, 5u),
        ).r;
        coat.roughness = clamp(surface.coat.y * sample_material(
            coat_rough_image, coat_rough_sampler, material_coordinates(input, surface, g, 6u),
        ).g, 0.045, 1.0);
        coat.normal = mapped_normal(input, surface, g, front, n, 7u, surface.coat.z, coat_normal_image, coat_normal_sampler);
    }
    return coat;
}

struct SheenLayer {
    color: vec3f,
    roughness: f32,
};

fn sheen_layer(input: Varyings, surface: SurfaceData, g: MaterialGradients) -> SheenLayer {
    var sheen = SheenLayer(vec3f(0.0), 0.0);
    if any(surface.sheen.rgb > vec3f(0.0)) {
        sheen.color = surface.sheen.rgb * sample_material(
            sheen_image, sheen_sampler, material_coordinates(input, surface, g, 8u),
        ).rgb;
        sheen.roughness = clamp(surface.sheen.w * sample_material(
            sheen_rough_image, sheen_rough_sampler, material_coordinates(input, surface, g, 9u),
        ).a, 0.07, 1.0);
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
