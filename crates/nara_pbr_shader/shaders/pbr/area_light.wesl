import package::core::math::{PI, unit};
import package::pbr::bindings::Light;

const AREA = 3u;
const AREA_SAMPLE_COUNT = 4u;
const GAUSS_NODE = 0.57735026919;

fn area_incident(light: Light, delta: vec3f, fraction: f32, weight: f32) -> vec4f {
    if !(light.position_range.w > 0.0) { return vec4f(0.0); }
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
    let root_area = sqrt(max(light.projector_right.w * fraction, 0.0));
    // Divide in square-root space and cap each node's solid-angle weight at pi/2.
    let root_solid_angle = root_area / max(distance, max(0.1, root_area * 0.7978845608));
    let attenuation = root_solid_angle * root_solid_angle * weight * facing * window * window;
    return vec4f(l, attenuation);
}

fn area_projection(light: Light, delta: vec3f) -> vec2f {
    let right = light.projector_right.xyz;
    let up = light.projector_up.xyz;
    let x = unit(right, vec3f(0.0));
    let y = cross(light.direction_outer.xyz, x);
    let across = dot(y, up);
    if abs(across) <= 1e-12 || dot(x, right) <= 1e-12 { return vec2f(0.0); }
    let v = dot(y, delta) / across;
    return vec2f(dot(x, delta - up * v) / dot(x, right), v);
}

fn area_closest_point(light: Light, delta: vec3f) -> vec3f {
    let right = light.projector_right.xyz;
    let up = light.projector_up.xyz;
    let uv = area_projection(light, delta);
    if all(abs(uv) <= vec2f(1.0)) {
        return right * uv.x + up * uv.y;
    }
    var nearest = vec3f(0.0);
    var distance = 3.402823e38;
    for (var edge = 0u; edge < 4u; edge += 1u) {
        let axis = select(right, up, edge >= 2u);
        let center = select(up, right, edge >= 2u) * select(-1.0, 1.0, (edge & 1u) != 0u);
        let direction = unit(axis, vec3f(0.0));
        let point = center + axis * clamp(dot(delta - center, direction) / max(dot(axis, direction), 1e-12), -1.0, 1.0);
        let candidate = length(point - delta);
        if candidate < distance {
            distance = candidate;
            nearest = point;
        }
    }
    return nearest;
}

fn area_sample_bounds(light: Light, relative: vec3f) -> vec4f {
    let delta = relative - light.position_range.xyz;
    let range = light.position_range.w;
    if !(range > 0.0) { return vec4f(0.0); }
    let height = dot(delta / range, light.direction_outer.xyz);
    let radius = range * sqrt(max(0.0, 1.0 - height * height));
    let right = light.projector_right.xyz;
    let up = light.projector_up.xyz;
    let x = unit(right, vec3f(0.0));
    let across = dot(cross(light.direction_outer.xyz, x), up);
    if abs(across) <= 1e-12 || dot(x, right) <= 1e-12 { return vec4f(0.0); }
    let center = area_projection(light, delta);
    // Project the range sphere's cross-section onto both axes of the emitter, allowing shear.
    let span = vec2f(length(vec2f(1.0, dot(x, up) / across)) * (radius / dot(x, right)), radius / abs(across));
    return clamp(vec4f(center - span, center + span), vec4f(-1.0), vec4f(1.0));
}

fn area_light_sample(light: Light, relative: vec3f, bounds: vec4f, sample_index: u32) -> vec4f {
    let half_span = (bounds.zw - bounds.xy) * 0.5;
    let fraction = half_span.x * half_span.y;
    if fraction <= 0.0 {
        return vec4f(0.0);
    }
    // The two Gauss-Legendre nodes on each axis have equal weights.
    let x = select(-GAUSS_NODE, GAUSS_NODE, (sample_index & 1u) != 0u);
    let y = select(-GAUSS_NODE, GAUSS_NODE, (sample_index & 2u) != 0u);
    let uv = (bounds.xy + bounds.zw) * 0.5 + half_span * vec2f(x, y);
    let center = light.position_range.xyz - relative;
    var delta = center + light.projector_right.xyz * uv.x + light.projector_up.xyz * uv.y;
    // At a clipped corner the closest point can be in range even with every quadrature node outside.
    if sample_index == 0u && length(delta) >= light.position_range.w {
        delta = center + area_closest_point(light, -center);
    }
    return area_incident(light, delta, fraction, 1.0);
}

fn area_light_center(light: Light, relative: vec3f) -> vec4f {
    return area_incident(light, light.position_range.xyz - relative, 1.0, f32(AREA_SAMPLE_COUNT));
}

fn area_light_specular(light: Light, relative: vec3f, n: vec3f, v: vec3f, rough: f32) -> vec4f {
    let center = light.position_range.xyz - relative;
    let normal = light.direction_outer.xyz;
    let reflected = reflect(-v, n);
    let facing = dot(normal, reflected);
    var delta = center;
    if abs(facing) > 1e-5 {
        let depth = dot(normal, center) / facing;
        if depth > 0.0 && depth < 3.402823e38 {
            // Project the mirror ray onto the rectangle, allowing shear in the entity transform.
            let hit = reflected * depth - center;
            delta += area_closest_point(light, hit);
        }
    }
    let incident = area_incident(light, delta, 1.0, f32(AREA_SAMPLE_COUNT));
    // A one-point approximation must not collect more solid angle than the GGX peak can reflect.
    // Outside the emitter the BRDF still provides the roughness-dependent falloff.
    let lobe = (4.0 * PI) * pow(rough, 4.0) * max(0.001, dot(n, v));
    return vec4f(incident.xyz, min(incident.w, lobe));
}
