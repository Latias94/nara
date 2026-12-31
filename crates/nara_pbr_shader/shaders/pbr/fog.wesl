import package::pbr::bindings::view;
import package::pbr::vertex::camera_eye_relative;
import package::pbr::fog_profile::apply_fog_with;

fn apply_fog(shaded: vec3f, relative: vec3f) -> vec3f {
    return apply_fog_with(shaded, relative, view.fog, camera_eye_relative(), view.forward.xyz);
}
