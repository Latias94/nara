@if(RASTER_LIGHTING && (NORMAL_LIGHTING || FORWARD_LIGHTING))
@group(3) @binding(7) var shadow_geometry: texture_2d<u32>;
@elif(RASTER_LIGHTING)
@group(0) @binding(7) var shadow_geometry: texture_2d<u32>;
@elif(NORMAL_LIGHTING || FORWARD_LIGHTING)
@group(3) @binding(7) var<storage, read> shadow_geometry: array<vec4u>;
@else
@group(0) @binding(7) var<storage, read> shadow_geometry: array<vec4u>;

fn geometry_word(index: u32) -> vec4u {
    @if(RASTER_LIGHTING) {
        let width = textureDimensions(shadow_geometry).x;
        return textureLoad(shadow_geometry, vec2i(vec2u(index % width, index / width)), 0);
    }
    @else return shadow_geometry[index];
}

fn geometry_vertex(base: u32, index: u32) -> vec2f {
    let pair = bitcast<vec4f>(geometry_word(base + index / 2u));
    return select(pair.xy, pair.zw, (index & 1u) != 0u);
}

fn geometry_clip_axis(interval: vec2f, start: f32, delta: f32, low: f32, high: f32) -> vec2f {
    if delta == 0.0 {
        return select(interval, vec2f(1.0, 0.0), start < low || start > high);
    }
    let near = (low - start) / delta;
    let far = (high - start) / delta;
    return vec2f(max(interval.x, min(near, far)), min(interval.y, max(near, far)));
}

struct GeometryRay {
    start: vec3f,
    delta: vec3f,
    // Divide by the dominant XY component to express both sides and crossings in world units.
    direction: vec2f,
    along_axis: u32,
    span: f32,
};

fn geometry_projection(ray: GeometryRay, point: vec2f) -> vec2f {
    let relative = point - ray.start.xy;
    let side = dot(relative, vec2f(-ray.direction.y, ray.direction.x));
    return vec2f(relative[ray.along_axis] * ray.direction[ray.along_axis], side);
}

// Integrate the signed crossing contributions of a simple polygon. This sums all disjoint
// intervals of a concave caster without storing or sorting intersections in the shader.
// An opaque ray hit returns a negative sentinel, including contact with a closed boundary.
fn geometry_contour_fraction(ray: GeometryRay, shape: vec4u, interval: vec2f, opaque: bool) -> f32 {
    let limits = ray.span * interval;
    var previous = geometry_projection(ray, geometry_vertex(shape.x, shape.y - 1u));
    var filled = 0.0;
    var winding_at_start = 0;
    for (var i = 0u; i < shape.y; i += 1u) {
        let current = geometry_projection(ray, geometry_vertex(shape.x, i));
        if opaque && current.y == 0.0 {
            let left = select(current.x, min(previous.x, current.x), previous.y == 0.0);
            let right = select(current.x, max(previous.x, current.x), previous.y == 0.0);
            if left <= limits.y && right >= limits.x {
                return -1.0;
            }
        }
        // Half-open crossing test counts each vertex only once when building a filled interval.
        if (previous.y > 0.0) != (current.y > 0.0) {
            let event = mix(previous.x, current.x, previous.y / (previous.y - current.y));
            if opaque && event >= limits.x && event <= limits.y {
                return -1.0;
            }
            let sign = select(-1, 1, previous.y > 0.0);
            winding_at_start += select(0, sign, event > limits.x);
            filled += f32(sign) * (clamp(event, limits.x, limits.y) - limits.x);
        }
        previous = current;
    }
    if opaque && winding_at_start != 0 {
        return -1.0;
    }
    if ray.span == 0.0 {
        return select(0.0, interval.y - interval.x, winding_at_start != 0);
    }
    return min(abs(filled) / ray.span, interval.y - interval.x);
}

fn geometry_trace(start: vec3f, end: vec3f, owner: vec2u, cull_mask: u32) -> vec3f {
    let delta = end - start;
    let axis = select(0u, 1u, abs(delta.y) > abs(delta.x));
    let span = abs(delta[axis]);
    var direction = vec2f(1.0, 0.0);
    if span > 0.0 {
        direction = delta.xy / span;
    }
    let ray = GeometryRay(start, delta, direction, axis, span);
    let end_of_nodes = geometry_word(0u).x;
    var visibility = vec3f(1.0);
    var node = 1u;
    while node < end_of_nodes {
        let link = geometry_word(node + 1u);
        if (link.z & cull_mask) == 0u {
            node = link.x;
            continue;
        }
        let bounds = bitcast<vec4f>(geometry_word(node));
        var interval = geometry_clip_axis(vec2f(0.0, 1.0), start.x, delta.x, bounds.x, bounds.z);
        interval = geometry_clip_axis(interval, start.y, delta.y, bounds.y, bounds.w);
        if interval.x > interval.y {
            node = link.x;
            continue;
        }
        if link.y == 0u {
            node += 2u;
            continue;
        }
        node = link.x;

        let shape = geometry_word(link.y);
        let medium = geometry_word(link.y + 1u);
        if (shape.w & 1u) != 0u && all(medium.xy == owner) {
            continue;
        }
        if (shape.w & 2u) != 0u {
            interval = geometry_clip_axis(interval, start.z, delta.z, 0.0, bitcast<f32>(medium.z));
            if interval.x > interval.y {
                continue;
            }
        }
        let transmission = bitcast<vec4f>(geometry_word(link.y + 2u)).rgb;
        let fraction = geometry_contour_fraction(ray, shape, interval, all(transmission == vec3f(0.0)));
        if fraction < 0.0 {
            return vec3f(0.0);
        }
        if fraction > 0.0 {
            let traveled = delta * fraction;
            let largest = max(max(abs(traveled.x), abs(traveled.y)), abs(traveled.z));
            if largest > 0.0 {
                let exponent = min((largest / bitcast<f32>(medium.w)) * length(traveled / largest), 3.402823e38);
                let opaque_channels = transmission == vec3f(0.0);
                let positive = select(transmission, vec3f(1.0), opaque_channels);
                visibility *= select(pow(positive, vec3f(exponent)), vec3f(0.0), opaque_channels);
                if all(visibility == vec3f(0.0)) {
                    return visibility;
                }
            }
        }
    }
    return visibility;
}

fn geometry_visibility(start: vec2f, end: vec2f, start_height: f32, end_height: f32,
                       owner: vec2u, shadow_cull_mask: u32, aperture: f32) -> vec3f {
    @if(!RASTER_LIGHTING) {
        if aperture > 0.0 {
            let delta = end - start;
            let largest = max(abs(delta.x), abs(delta.y));
            var axis = vec2f(0.0, 1.0);
            if largest > 0.0 {
                axis = normalize(vec2f(-delta.y, delta.x) / largest);
            }
            var sum = vec3f(0.0);
            for (var i = 0; i < 5; i += 1) {
                let sample_end = end + axis * (0.5 * f32(i - 2) * aperture);
                sum += geometry_trace(vec3f(start, start_height), vec3f(sample_end, end_height), owner, shadow_cull_mask);
            }
            return 0.2 * sum;
        }
    }
    return geometry_trace(vec3f(start, start_height), vec3f(end, end_height), owner, shadow_cull_mask);
}
