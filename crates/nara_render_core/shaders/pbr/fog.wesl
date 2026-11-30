import package::pbr::bindings::view;
import package::pbr::fog_profile::apply_fog_with;

fn apply_fog(shaded: vec3f, world: vec3f) -> vec3f {
    return apply_fog_with(shaded, world, view.fog, view.eye, view.forward.xyz);
}
