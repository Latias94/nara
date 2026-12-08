import package::pbr::bindings::view;
import package::pbr::fog_profile::apply_fog_with;

fn apply_fog(shaded: vec3f, relative: vec3f) -> vec3f {
    return apply_fog_with(shaded, relative, view.fog, vec4f(0.0, 0.0, 0.0, view.eye.w), view.forward.xyz);
}
