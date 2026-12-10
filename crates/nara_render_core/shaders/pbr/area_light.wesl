import package::core::math::{PI, unit};
import package::pbr::bindings::Light;

const AREA = 3u;
const AREA_SAMPLE_COUNT = 4u;
const GAUSS_NODE = 0.57735026919;

fn area_incident(light: Light, delta: vec3f, weight: f32) -> vec4f {
    let ratio = length(delta / light.position_range.w);
    if !(ratio < 1.0) {
        return vec4f(0.0);
    }
    let l = unit(delta, vec3f(0.0));
    let cosine = dot(-l, light.direction_outer.xyz);
    let facing = select(max(cosine, 0.0), abs(cosine), light.direction_outer.w > 0.0);
    let ratio_squared = ratio * ratio;
    let window = 1.0 - ratio_squared * ratio_squared;
    let distance = ratio * light.position_range.w;
    let root_area = sqrt(light.projector_right.w);
    // Divide in square-root space and cap each node's solid-angle weight at pi/2.
    let root_solid_angle = root_area / max(distance, max(0.1, root_area * 0.7978845608));
    let attenuation = root_solid_angle * root_solid_angle * weight * facing * window * window;
    return vec4f(l, attenuation);
}

fn area_light_sample(light: Light, relative: vec3f, sample_index: u32) -> vec4f {
    // The two Gauss-Legendre nodes on each axis have equal weights.
    let x = select(-GAUSS_NODE, GAUSS_NODE, (sample_index & 1u) != 0u);
    let y = select(-GAUSS_NODE, GAUSS_NODE, (sample_index & 2u) != 0u);
    let delta = (light.position_range.xyz - relative) + light.projector_right.xyz * x + light.projector_up.xyz * y;
    return area_incident(light, delta, 1.0);
}

fn area_light_center(light: Light, relative: vec3f) -> vec4f {
    return area_incident(light, light.position_range.xyz - relative, f32(AREA_SAMPLE_COUNT));
}

fn area_light_specular(light: Light, relative: vec3f, n: vec3f, v: vec3f, rough: f32) -> vec4f {
    let center = light.position_range.xyz - relative;
    let normal = light.direction_outer.xyz;
    let reflected = reflect(-v, n);
    let facing = dot(normal, reflected);
    var delta = center;
    if abs(facing) > 1e-5 {
        let depth = dot(normal, center) / facing;
        if depth > 0.0 && depth < 3.4028234e38 {
            // Project the mirror ray onto the rectangle, allowing shear in the entity transform.
            let hit = reflected * depth - center;
            let right = light.projector_right.xyz;
            let up = light.projector_up.xyz;
            let x = unit(right, vec3f(0.0));
            let y = cross(normal, x);
            let t = clamp(dot(y, hit) / dot(y, up), -1.0, 1.0);
            let s = clamp(dot(x, hit - up * t) / dot(x, right), -1.0, 1.0);
            delta += right * s + up * t;
        }
    }
    let incident = area_incident(light, delta, f32(AREA_SAMPLE_COUNT));
    // A one-point approximation must not collect more solid angle than the GGX peak can reflect.
    // Outside the emitter the BRDF still provides the roughness-dependent falloff.
    let lobe = (4.0 * PI) * pow(rough, 4.0) * max(0.001, dot(n, v));
    return vec4f(incident.xyz, min(incident.w, lobe));
}
