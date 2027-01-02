// Painterly World operates on straight color internally and restores the scene's coverage.
struct Uniform {
    clip_to_world: mat4x4f,
    eye_time: vec4f,
    sun_direction: vec4f,
    lanterns: array<vec4f, 3>,
    options: vec4u,
    origin: vec4u,
    raster: vec4u,
}

@group(0) @binding(2) var scene: texture_2d<f32>;
@group(0) @binding(3) var reverse_depth: texture_depth_2d;
@group(0) @binding(4) var view_normals: texture_2d<f32>;
@group(0) @binding(0) var<uniform> settings: Uniform;
@group(0) @binding(5) var tensor_smooth_map: texture_2d<f32>;

const LUMA = vec3f(0.2126, 0.7152, 0.0722);

@vertex
fn vs_main(@builtin(vertex_index) vertex: u32) -> @builtin(position) vec4f {
    let positions = array(vec2f(-1., -1.), vec2f(3., -1.), vec2f(-1., 3.));
    return vec4f(positions[vertex], 0., 1.);
}

fn raster_pixel(p: vec2i) -> vec2i {
    return clamp(p, vec2i(0), vec2i(settings.options.zw) - 1);
}

fn sanitize_hdr(raw: vec4f) -> vec4f {
    let rgb = select(vec3f(0.), max(raw.rgb, vec3f(0.)), abs(raw.rgb) <= vec3f(65504.));
    let a = select(0., clamp(raw.a, 0., 1.), abs(raw.a) <= 1.0e6);
    return vec4f(rgb, a);
}

fn straight(hdr: vec4f) -> vec3f {
    if hdr.a <= 0. {
        return vec3f(0.);
    }
    return clamp(hdr.rgb / hdr.a, vec3f(0.), vec3f(65504.));
}

fn compress(rgb: vec3f) -> vec3f {
    return rgb / (1. + rgb);
}

fn expand(pigment: vec3f) -> vec3f {
    let bounded = clamp(pigment, vec3f(0.), vec3f(0.998));
    return bounded / (1. - bounded);
}

fn tone_at(p: vec2i) -> vec3f {
    return compress(straight(sanitize_hdr(textureLoad(scene, vec2i(settings.origin.xy) + raster_pixel(p), 0))));
}

fn geometry_pixel(p: vec2i) -> vec2i {
    let uv = (vec2f(p) + 0.5) / vec2f(settings.options.zw);
    let local = floor(uv * vec2f(settings.raster.zw) + bitcast<vec2f>(settings.origin.zw));
    return vec2i(settings.raster.xy) + clamp(vec2i(local), vec2i(0), vec2i(settings.raster.zw) - 1);
}

fn eye_distance(p: vec2i, depth: f32) -> f32 {
    let uv = (vec2f(p) + 0.5) / vec2f(settings.options.zw);
    let h = settings.clip_to_world * vec4f(uv * vec2f(2., -2.) + vec2f(-1., 1.), depth, 1.);
    return length(h.xyz / max(abs(h.w), 0.000001) - settings.eye_time.xyz);
}

@fragment
fn structure_tensor(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let p = vec2i(position.xy);
    let center_depth = textureLoad(reverse_depth, geometry_pixel(p), 0);
    var gradient = vec2f(0.);
    var depth_gradient = vec2f(0.);
    var normal_dx = vec3f(0.);
    var normal_dy = vec3f(0.);
    for (var y = -1; y <= 1; y++) {
        for (var x = -1; x <= 1; x++) {
            let tap = raster_pixel(p + vec2i(x, y));
            let sobel = 0.125 * vec2f(f32(x * (2 - abs(y))), f32(y * (2 - abs(x))));
            let depth = textureLoad(reverse_depth, geometry_pixel(tap), 0);
            let n = textureLoad(view_normals, geometry_pixel(tap), 0).xyz;
            gradient += sobel * dot(tone_at(tap), LUMA);
            depth_gradient += sobel * clamp((depth - center_depth) / max(center_depth, 0.0001), -2., 2.);
            normal_dx += sobel.x * n;
            normal_dy += sobel.y * n;
        }
    }
    // Normal-gradient length is invariant under the view-to-world rotation.
    let normal_edge = sqrt(dot(normal_dx, normal_dx) + dot(normal_dy, normal_dy));
    let distance_fade = (1. - smoothstep(32., 132., eye_distance(p, center_depth)))
        * smoothstep(0.0004, 0.0017, center_depth);
    let edge = distance_fade * clamp(length(depth_gradient) * 4.6 + normal_edge * 1.08, 0., 1.);
    return vec4f(gradient.x * gradient.x, gradient.x * gradient.y, gradient.y * gradient.y, edge);
}

@fragment
fn tensor_smooth(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let p = vec2i(position.xy);
    let last = vec2i(textureDimensions(scene)) - 1;
    let binomial = array(1., 4., 6., 4., 1.);
    var mean = vec4f(0.);
    for (var y = -2; y <= 2; y++) {
        for (var x = -2; x <= 2; x++) {
            let q = clamp(p + vec2i(x, y), vec2i(0), last);
            mean += textureLoad(scene, q, 0) * (binomial[x + 2] * binomial[y + 2] / 256.);
        }
    }
    let trace = mean.x + mean.z;
    let axis = vec2f(mean.x - mean.z, 2. * mean.y);
    let difference = length(axis);
    let lambda1 = 0.5 * (trace + difference);
    let lambda2 = max(0., 0.5 * (trace - difference));
    var tangent = vec2f(1., 0.);
    if difference > 0.0000001 {
        // The smaller eigenvector is perpendicular to the principal gradient.
        let angle = 0.5 * atan2(axis.y, axis.x);
        tangent = vec2f(-sin(angle), cos(angle));
    }
    let anisotropy = (lambda1 - lambda2) / (lambda1 + lambda2 + 0.0001);
    let edge = mix(mean.w, textureLoad(scene, p, 0).w, 0.58);
    return vec4f(tangent, anisotropy, edge);
}

fn perpendicular(v: vec2f) -> vec2f {
    return vec2f(-v.y, v.x);
}

fn saturation(color: vec3f, amount: f32) -> vec3f {
    return mix(vec3f(dot(color, LUMA)), color, amount);
}

fn world_normal(view_normal: vec3f) -> vec3f {
    // A perspective inverse's X and Y columns point along camera right and up.
    let right = normalize(settings.clip_to_world[0].xyz);
    let up = normalize(settings.clip_to_world[1].xyz);
    return mat3x3f(right, up, cross(right, up)) * view_normal;
}

fn ghibli(p: vec2i, color: vec3f, depth: f32, contour: f32) -> vec3f {
    let luma = dot(color, LUMA);
    let normal = textureLoad(view_normals, geometry_pixel(p), 0);
    let ground = smoothstep(0.0005, 0.002, depth) * normal.w;
    let sun = -settings.sun_direction.xyz;
    let facing_sun = 0.5 + 0.5 * dot(world_normal(normal.xyz), sun);
    let shading = mix(luma, facing_sun, 0.42 * ground);
    let ramp = 0.22 * smoothstep(0.24, 0.27, shading)
        + 0.42 * smoothstep(0.45, 0.48, shading)
        + 0.36 * smoothstep(0.66, 0.69, shading);
    let shadow = saturation(color, 1.18) * vec3f(0.68, 0.80, 1.09) + vec3f(0.006, 0.012, 0.032);
    let cream = saturation(color, 1.28) * vec3f(1.13, 1.06, 0.91) + vec3f(0.024, 0.016, 0.006);
    let cel = mix(color, mix(shadow, cream, ramp), ground * 0.84);
    let sky = mix(color, color * vec3f(1.03, 1.022, 1.005), (1. - ground) * smoothstep(0.25, 0.75, luma));
    let ink = mix(cel * 0.34, vec3f(0.13, 0.075, 0.058) * (0.55 + luma), 0.54);
    return mix(cel + sky - color, ink, ground * smoothstep(0.11, 0.46, contour) * 0.84);
}

// Gaussian radial weights with annular area and an overlapping angular window. Each
// sector accumulates its own first and second moments in compressed RGB.
fn kuwahara(pixel: vec2i, center: vec3f, tangent: vec2f, anisotropy: f32) -> vec3f {
    let stretch = 1. + 0.72 * anisotropy;
    let across = perpendicular(tangent) / stretch;
    let along = tangent * stretch;
    let bearings = array(
        vec2f(1., 0.), vec2f(0.70710678, 0.70710678), vec2f(0., 1.), vec2f(-0.70710678, 0.70710678),
        vec2f(-1., 0.), vec2f(-0.70710678, -0.70710678), vec2f(0., -1.), vec2f(0.70710678, -0.70710678),
    );
    let angles = array(vec2f(0.92387953, -0.38268343), vec2f(1., 0.), vec2f(0.92387953, 0.38268343));
    let radii = array(1.15, 2.4, 3.65, 4.9);
    let gaussian = array(0.94, 1.27, 0.98, 0.49);
    var result = vec3f(0.);
    var reliability_sum = 0.;
    for (var sector = 0u; sector < 8u; sector++) {
        var sum = center * 0.86;
        var squared = center * center * 0.86;
        var weights = 0.86;
        let bearing = bearings[sector];
        for (var ray = 0u; ray < 3u; ray++) {
            let q = bearing * angles[ray].x + perpendicular(bearing) * angles[ray].y;
            let direction = q.x * along + q.y * across;
            for (var ring = 0u; ring < 4u; ring++) {
                let tap = pixel + vec2i(round(direction * radii[ring]));
                let sample = tone_at(tap);
                let weight = gaussian[ring] * select(0.62, 1., ray == 1u);
                sum += weight * sample;
                squared += weight * sample * sample;
                weights += weight;
            }
        }
        let mean = sum / weights;
        let variance = max(squared / weights - mean * mean, vec3f(0.));
        let scaled_variance = dot(variance, vec3f(114., 164., 90.));
        let reliability = 1. / (1. + scaled_variance * scaled_variance);
        result += mean * reliability;
        reliability_sum += reliability;
    }
    return result / max(reliability_sum, 0.0001);
}

fn hash(pixel: vec2i) -> f32 {
    let p = bitcast<vec2u>(pixel);
    var n = (p.x * 1597334677u) ^ (p.y * 3812015801u);
    n = (n ^ (n >> 16u)) * 2246822519u;
    n = (n ^ (n >> 13u)) * 3266489917u;
    return f32(n ^ (n >> 16u)) * (1. / 4294967296.);
}

fn paper_noise(p: vec2f) -> f32 {
    let cell = vec2i(floor(p));
    let f = fract(p);
    let blend = f * f * (3. - 2. * f);
    let a = mix(hash(cell), hash(cell + vec2i(1, 0)), blend.x);
    let b = mix(hash(cell + vec2i(0, 1)), hash(cell + vec2i(1, 1)), blend.x);
    return mix(a, b, blend.y);
}

fn oil_relief(p: vec2f, tangent: vec2f, anisotropy: f32, pigment: vec3f) -> vec3f {
    let fiber = sin(p.x * 1.69) * cos(p.y * 1.93) + cos(p.x * 1.69) * sin(p.y * 1.93) * 0.36;
    let tooth = paper_noise(p * 0.28) - 0.5;
    let curl = paper_noise(p * 0.068);
    let across = perpendicular(tangent);
    let ridge = cos(dot(p, across) * 0.92 + curl * 6.7 + tooth * 0.92);
    let light = dot(across, vec2f(-0.52, -0.67));
    let sheen = fiber * 0.008 + ridge * light * (0.007 + 0.036 * anisotropy) * (0.34 + 0.66 * curl);
    let warm = saturation(pigment, 1.19) * vec3f(1.05, 1.006, 0.94);
    let lacquer = smoothstep(0.006, 0.17, dot(pigment, LUMA));
    return warm * (1. + sheen * 2.) + max(sheen, 0.) * lacquer * vec3f(0.19, 0.135, 0.082);
}

fn watercolor(p: vec2i, color: vec3f, tensor: vec4f, depth: f32) -> vec3f {
    let stroke = vec2i(round(tensor.xy * 2.5));
    let across = vec2i(round(perpendicular(tensor.xy) * 1.5));
    let along_wash = (tone_at(p - stroke) + tone_at(p + stroke)) * 0.5;
    let across_wash = (tone_at(p - across) + tone_at(p + across)) * 0.5;
    let wet = mix(color, mix(along_wash, across_wash, 0.34), 0.48);
    let tooth = paper_noise(vec2f(p) * vec2f(0.42, 0.55));
    let grain = (tooth * 0.67 + hash(p) * 0.33) - 0.5;
    let contour = smoothstep(0.055, 0.46, tensor.w) * smoothstep(0., 0.0012, depth);
    let pigment = saturation(wet, 1.09 + contour * 0.26) * (1. - contour * 0.27);
    let density = (1. - dot(wet, LUMA)) * (0.032 + 0.046 * contour);
    let paper = vec3f(0.70, 0.62, 0.49);
    let paper_lift = (0.10 + 0.21 * smoothstep(0.34, 0.71, dot(wet, LUMA))) * (1. - contour * 0.88);
    return pigment + grain * density * vec3f(0.85, 0.98, 1.16) + max(paper - pigment, vec3f(0.)) * paper_lift;
}

fn night_cafe(p: vec2i, color: vec3f, tensor: vec4f, depth: f32) -> vec3f {
    let point = vec2f(p) + 0.5;
    let scale = f32(settings.options.w) / 720.;
    var flow = tensor.xy;
    var pool = 0.;
    for (var i = 0u; i < 3u; i++) {
        let lantern = settings.lanterns[i];
        let offset = (point - lantern.xy) / max(scale, 0.1);
        let radius = length(offset);
        let radial = offset / max(radius, 1.);
        let weight = smoothstep(3., 15., radius) * (1. - smoothstep(20., 125., radius)) * lantern.z;
        let swirl = perpendicular(radial) + 0.24 * radial;
        flow += select(-swirl, swirl, dot(swirl, flow) >= 0.) * (1.30 * weight);
        pool = max(pool, (1. - smoothstep(3., 97., radius)) * lantern.z);
    }
    let tangent = flow / max(length(flow), 0.0001);
    let anisotropy = max(tensor.z, pool * 0.82);
    let paint = kuwahara(p, color, tangent, anisotropy);
    let sky = 1. - smoothstep(0., 0.001, depth);
    let light = dot(color, LUMA);
    // Preserve individual points of starlight through the sector averaging.
    let stars = sky * smoothstep(0.002, 0.070, light - dot(paint, LUMA));
    let relief = oil_relief(point, tangent, anisotropy, paint);
    let painted = mix(mix(paint, relief, 0.23 + 0.65 * anisotropy), color, stars * 0.90);
    let golden = smoothstep(-0.005, 0.08, color.r - color.b) * (0.45 + pool * 0.55);
    let cobalt = painted * vec3f(0.62, 0.92, 1.50) + vec3f(0.0003, 0.0013, 0.0034) * (1. - light);
    let ochre = painted * vec3f(1.14, 1.025, 0.79) + vec3f(0.018, 0.008, 0.001) * pool;
    let shimmer = 1. + 0.075 * stars * sin(settings.eye_time.w * 1.7 + hash(p) * 6.2831853);
    return mix(cobalt, ochre, golden) * shimmer;
}

@fragment
fn split_divider(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let p = vec2i(position.xy) - vec2i(settings.origin.xy);
    let center = i32(settings.options.z / 2u);
    if p.x == center - 1 || p.x == center {
        // Stay below bloom threshold so the divider stays crisp without bleeding into either half.
        return vec4f(0.92, 0.88, 0.80, 1.);
    }
    return sanitize_hdr(textureLoad(scene, vec2i(settings.origin.xy) + p, 0));
}

@fragment
fn stylize(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let p = vec2i(position.xy) - vec2i(settings.origin.xy);
    let hdr = sanitize_hdr(textureLoad(scene, vec2i(settings.origin.xy) + p, 0));
    if settings.options.y != 0u {
        let center = i32(settings.options.z / 2u);
        if p.x == center - 1 || p.x == center {
            // Stay below bloom threshold so the divider stays crisp without bleeding into either half.
            return vec4f(0.92, 0.88, 0.80, 1.);
        }
        if p.x < center {
            return hdr;
        }
    }
    if settings.options.x == 0u {
        return hdr;
    }
    let depth = textureLoad(reverse_depth, geometry_pixel(p), 0);
    let tensor = textureLoad(tensor_smooth_map, p, 0);
    let source = straight(hdr);
    let tone = compress(source);
    var pigment = tone;
    switch settings.options.x {
        case 1u: { pigment = ghibli(p, tone, depth, tensor.w); }
        case 2u: {
            let paint = kuwahara(p, tone, tensor.xy, tensor.z);
            pigment = oil_relief(position.xy - vec2f(settings.origin.xy), tensor.xy, tensor.z, paint);
        }
        case 3u: { pigment = watercolor(p, tone, tensor, depth); }
        case 4u: { pigment = night_cafe(p, tone, tensor, depth); }
        default: {}
    }
    // Preserve premultiplied HDR radiance directly in the hottest specular, sun, and emissive cores.
    let peak = max(tone.r, max(tone.g, tone.b));
    let highlights = smoothstep(0.71, 0.98, peak);
    let ceiling = max(source * 1.18, vec3f(0.75)) + 0.35;
    let stylized = min(expand(pigment), ceiling) * hdr.a;
    return vec4f(mix(stylized, hdr.rgb, highlights), hdr.a);
}
