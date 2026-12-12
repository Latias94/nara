import package::pbr::bindings::{Light, view};
import package::pbr::cookie_projection::cookie_modulation;
import package::pbr::gi::lightmap_array;
import package::pbr::reflections::ibl_sampler;

fn light_cookie(light: Light, relative: vec3f) -> vec3f {
    if light.cookie_layer == 0u {
        return vec3f(1.0);
    }

    // This path runs inside the clustered light loop. Estimate a pixel at the receiver's
    // depth in the view plane so it also works across divergent light lists and probe faces.
    let viewport_size = 1.0 + (view.scene_color_bounds.zw - view.scene_color_bounds.xy)
        / view.attachment_inverse_size.xy;
    let clip_w = (view.world_to_clip * vec4f(relative, 1.0)).w;
    let step = (2.0 * clip_w) / viewport_size;
    let x = view.clip_to_world[0];
    let y = view.clip_to_world[1];
    let dx = (x.xyz - relative * x.w) * step.x;
    let dy = (y.xyz - relative * y.w) * step.y;
    return cookie_modulation(light, relative, mat3x3f(dx, dy, vec3f(0.0)), lightmap_array, ibl_sampler);
}
