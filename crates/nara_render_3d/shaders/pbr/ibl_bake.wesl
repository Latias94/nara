import package::core::math::{PI};
@if(ATMOSPHERIC_IBL) import package::pbr::atmosphere::{AtmosphereParams, DiskFilter, atmospheric_sky, disk_point_fraction};
import package::pbr::charlie::{charlie_lambda, charlie_masking, charlie_smith};
import package::pbr::irradiance::{IRRADIANCE_TERMS, irradiance_band_weight, irradiance_basis};

const IBL_TAU: f32 = 2.0 * PI;

@group(0) @binding(0) var output_cube: texture_storage_2d_array<rgba16float, write>;
@group(0) @binding(1) var hdr_source: texture_2d_array<f32>;
@group(0) @binding(2) var ldr_source: texture_2d<f32>;
@group(0) @binding(3) var radiance_cube: texture_cube<f32>;
@group(0) @binding(4) var input_sampler: sampler;
@group(0) @binding(5) var<storage, read_write> output_brdf: array<vec2u>;
@group(0) @binding(6) var<storage, read_write> output_irradiance: array<vec4f, IRRADIANCE_TERMS>;
@if(ATMOSPHERIC_IBL)
struct BakeAtmosphereParams {
    sky: AtmosphereParams,
    sunlit_coverage: vec4f,
    shadow_altitude: vec4f,
    directions: array<vec4f, 4>,
    weights: array<vec4f, 4>,
}
@if(ATMOSPHERIC_IBL) @group(0) @binding(7) var<uniform> atmosphere: BakeAtmosphereParams;
@group(0) @binding(8) var capture_faces: texture_2d_array<f32>;
const BRDF_LUT_SIZE: u32 = 128u;

fn face_uv(texel: vec2<f32>, side: u32) -> vec2<f32> {
    return texel * (2.0 / f32(side)) - 1.0;
}

// WebGPU cube sampling uses +X, -X, +Y, -Y, +Z, -Z, with V increasing down.
fn cube_direction(face: u32, uv: vec2<f32>) -> vec3<f32> {
    switch face {
        case 0u: { return vec3(1.0, -uv.y, -uv.x); }
        case 1u: { return vec3(-1.0, -uv.y, uv.x); }
        case 2u: { return vec3(uv.x, 1.0, uv.y); }
        case 3u: { return vec3(uv.x, -1.0, -uv.y); }
        case 4u: { return vec3(uv.x, -uv.y, 1.0); }
        default: { return vec3(-uv.x, -uv.y, -1.0); }
    }
}

@compute @workgroup_size(8, 8, 1)
fn project_capture(@builtin(global_invocation_id) id: vec3u) {
    let side = textureDimensions(output_cube);
    if any(id.xy >= side) || id.z >= 6u {
        return;
    }
    // The faces were rendered with right-handed cameras to preserve mesh winding.
    // WebGPU's cube addressing reverses the horizontal axis of each face.
    let uv = (vec2f(id.xy) + 0.5) / vec2f(side);
    let sample = textureSampleLevel(capture_faces, input_sampler, vec2f(1.0 - uv.x, uv.y), i32(id.z), 0.0);
    textureStore(output_cube, id.xy, id.z, sample);
}

struct CubeAddress {
    uv: vec2<f32>,
    face: u32,
};

fn cube_address(ray: vec3<f32>) -> CubeAddress {
    let axis = abs(ray);
    if axis.x >= max(axis.y, axis.z) {
        let positive = ray.x >= 0.0;
        let uv = vec2(select(ray.z, -ray.z, positive), -ray.y) / axis.x;
        return CubeAddress(uv * 0.5 + 0.5, select(1u, 0u, positive));
    }
    if axis.y >= axis.z {
        let positive = ray.y >= 0.0;
        let uv = vec2(ray.x, select(-ray.z, ray.z, positive)) / axis.y;
        return CubeAddress(uv * 0.5 + 0.5, select(3u, 2u, positive));
    }
    let positive = ray.z >= 0.0;
    let uv = vec2(select(-ray.x, ray.x, positive), -ray.y) / axis.z;
    return CubeAddress(uv * 0.5 + 0.5, select(5u, 4u, positive));
}

fn panorama_uv(direction: vec3<f32>) -> vec2<f32> {
    var longitude = 0.0;
    if any(direction.xz != vec2(0.0)) {
        longitude = atan2(direction.z, direction.x);
    }
    return vec2(longitude / IBL_TAU + 0.5, acos(clamp(direction.y, -1.0, 1.0)) / PI);
}

fn hdr_texel(texel: vec2<i32>, layer: u32, dimensions: vec2<i32>, panorama: bool) -> vec3<f32> {
    if panorama {
        let x = ((texel.x % dimensions.x) + dimensions.x) % dimensions.x;
        let y = clamp(texel.y, 0, dimensions.y - 1);
        return textureLoad(hdr_source, vec2(x, y), 0u, 0).rgb;
    }
    if all(texel >= vec2(0)) && all(texel < dimensions) {
        return textureLoad(hdr_source, texel, layer, 0).rgb;
    }
    // Bilinear filtering of the raw RGBA32F source crosses onto the adjacent cube face.
    let uv = face_uv(vec2<f32>(texel) + 0.5, u32(dimensions.x));
    let neighbor = cube_address(cube_direction(layer, uv));
    let pixel = clamp(vec2<i32>(neighbor.uv * vec2<f32>(dimensions)), vec2(0), dimensions - 1);
    return textureLoad(hdr_source, pixel, neighbor.face, 0).rgb;
}

fn sample_hdr(uv: vec2<f32>, layer: u32, dimensions: vec2<i32>, panorama: bool) -> vec3<f32> {
    let position = uv * vec2<f32>(dimensions) - 0.5;
    let pixel = vec2<i32>(floor(position));
    let fraction = fract(position);
    let a = hdr_texel(pixel, layer, dimensions, panorama);
    let b = hdr_texel(pixel + vec2(1, 0), layer, dimensions, panorama);
    let c = hdr_texel(pixel + vec2(0, 1), layer, dimensions, panorama);
    let d = hdr_texel(pixel + vec2(1, 1), layer, dimensions, panorama);
    return mix(mix(a, b, fraction.x), mix(c, d, fraction.x), fraction.y);
}

fn cube_jacobian(uv: vec2<f32>) -> f32 {
    let inverse_length = inverseSqrt(1.0 + dot(uv, uv));
    return inverse_length * inverse_length * inverse_length;
}

// Supersample the projection when the input covers multiple source texels per cube texel.
fn projection_steps(source_face_size: u32, output_side: u32) -> u32 {
    return clamp((source_face_size + output_side - 1u) / output_side, 1u, 4u);
}

@if(!ATMOSPHERIC_IBL)
@compute @workgroup_size(8, 8)
fn project_hdr(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(output_cube);
    if any(id.xy >= size) { return; }
    let dimensions = textureDimensions(hdr_source);
    let panorama = textureNumLayers(hdr_source) == 1u;
    let face_size = select(dimensions.x, dimensions.x / 4u, panorama);
    let steps = projection_steps(face_size, size.x);
    var sum = vec3(0.0);
    var weight = 0.0;
    for (var y = 0u; y < steps; y += 1u) {
        for (var x = 0u; x < steps; x += 1u) {
            let subtexel = (vec2<f32>(f32(x), f32(y)) + 0.5) / f32(steps);
            let uv = face_uv(vec2<f32>(id.xy) + subtexel, size.x);
            var source_uv = uv * 0.5 + 0.5;
            if panorama {
                source_uv = panorama_uv(normalize(cube_direction(id.z, uv)));
            }
            let area = cube_jacobian(uv);
            sum += area * sample_hdr(source_uv, id.z, vec2<i32>(dimensions), panorama);
            weight += area;
        }
    }
    textureStore(output_cube, id.xy, id.z, vec4(sum / weight, 1.0));
}

@if(!ATMOSPHERIC_IBL)
@compute @workgroup_size(8, 8)
fn project_ldr(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(output_cube);
    if any(id.xy >= size) { return; }
    let steps = projection_steps(textureDimensions(ldr_source).x / 4u, size.x);
    var sum = vec3(0.0);
    var weight = 0.0;
    for (var y = 0u; y < steps; y += 1u) {
        for (var x = 0u; x < steps; x += 1u) {
            let subtexel = (vec2<f32>(f32(x), f32(y)) + 0.5) / f32(steps);
            let uv = face_uv(vec2<f32>(id.xy) + subtexel, size.x);
            let direction = normalize(cube_direction(id.z, uv));
            let area = cube_jacobian(uv);
            // The source's texture format applies sRGB decoding before interpolation.
            sum += area * textureSampleLevel(ldr_source, input_sampler, panorama_uv(direction), 0.0).rgb;
            weight += area;
        }
    }
    textureStore(output_cube, id.xy, id.z, vec4(sum / weight, 1.0));
}

@if(ATMOSPHERIC_IBL)
fn cube_disk_filter(id: vec3u, direction: vec3f, texel_area: f32, side: u32, body: vec4f) -> DiskFilter {
    let axis = abs(body.xyz);
    let body_angle = 2.0 * max(axis.x, max(axis.y, axis.z)) / f32(side);
    let point = disk_point_fraction(body.w, body_angle);
    if point == 0.0 || dot(direction, body.xyz) <= 0.0 || length(cross(direction, body.xyz)) >= 2.0 * body_angle {
        return DiskFilter(0.0, point);
    }

    // Splat the unresolved emitter to its four bilinear texels. Remapping off-face
    // texels preserves their share of the solid angle at cube edges and corners.
    let address = cube_address(body.xyz);
    let position = address.uv * f32(side) - 0.5;
    let origin = vec2i(floor(position));
    let fraction = fract(position);
    let limit = vec2i(i32(side) - 1);
    var weight = 0.0;
    for (var y = 0; y < 2; y += 1) {
        for (var x = 0; x < 2; x += 1) {
            let neighbor = origin + vec2i(x, y);
            var texel = neighbor;
            var face = address.face;
            if any(neighbor < vec2i(0)) || any(neighbor > limit) {
                let uv = face_uv(vec2f(neighbor) + 0.5, side);
                let adjacent = cube_address(cube_direction(face, uv));
                texel = clamp(vec2i(adjacent.uv * f32(side)), vec2i(0), limit);
                face = adjacent.face;
            }
            if face == id.z && all(texel == vec2i(id.xy)) {
                let bilinear = mix(1.0 - fraction, fraction, vec2f(f32(x), f32(y)));
                weight += bilinear.x * bilinear.y;
            }
        }
    }
    return DiskFilter(weight / texel_area, point);
}

@if(ATMOSPHERIC_IBL)
@compute @workgroup_size(8, 8)
fn project_atmospheric_sky(@builtin(global_invocation_id) id: vec3u) {
    let size = textureDimensions(output_cube);
    if any(id.xy >= size) { return; }
    let uv = face_uv(vec2f(id.xy) + 0.5, size.x);
    let direction = normalize(cube_direction(id.z, uv));
    let step = 2.0 / f32(size.x);
    let footprint = step * inverseSqrt(1.0 + dot(uv, uv));
    let texel_area = step * step * cube_jacobian(uv);
    let sky = atmosphere.sky;
    let sun = cube_disk_filter(id, direction, texel_area, size.x, sky.sun);
    let moon = cube_disk_filter(id, direction, texel_area, size.x, sky.moon);
    var radiance = atmospheric_sky(direction, sky, footprint, sun, moon);
    let horizon = smoothstep(0.0, 0.10, direction.y);
    let altitude = atmosphere.shadow_altitude.w;
    let sunlight = smoothstep(-0.12, 0.18, sky.sun.y);
    let sunward = 0.5 + 0.5 * dot(direction, sky.sun.xyz);
    let light = mix(atmosphere.shadow_altitude.rgb, atmosphere.sunlit_coverage.rgb,
        sunlight * smoothstep(0.15, 0.95, sunward));
    let solar_energy = min(4.0, sky.sun_light.w / 8.0);
    let illumination = (0.012 + solar_energy * sunlight * (0.32 + 0.40 * max(sky.sun.y, 0.0))) * exp2(sky.appearance.w);
    let broad_deck = 0.68 + 0.32 * cos(dot(direction.xz, vec2f(4.0, 3.0)) + 1.7);
    let deck = horizon * broad_deck * atmosphere.sunlit_coverage.w
        * mix(1.0 - 0.45 * direction.y, 0.62 + 0.38 * direction.y, altitude);
    radiance = mix(radiance, light * illumination, deck);
    for (var i = 0u; i < 4u; i += 1u) {
        let lobe = atmosphere.directions[i];
        let weight = atmosphere.weights[i];
        if weight.a > 0.0 {
            let radius = max(lobe.w, footprint);
            let angular = smoothstep(cos(radius), cos(0.35 * radius), dot(direction, lobe.xyz));
            radiance = mix(radiance, light * (1.4 * illumination) * weight.rgb, horizon * angular * weight.a);
        }
    }
    textureStore(output_cube, id.xy, id.z, vec4f(min(radiance, vec3f(65504.0)), 1.0));
}

@if(!ATMOSPHERIC_IBL)
@compute @workgroup_size(8, 8)
fn downsample_radiance(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(output_cube);
    if any(id.xy >= size) { return; }
    var sum = vec3(0.0);
    var weight = 0.0;
    for (var y = 0u; y < 2u; y += 1u) {
        for (var x = 0u; x < 2u; x += 1u) {
            let subtexel = vec2<f32>(f32(x), f32(y)) * 0.5 + 0.25;
            let uv = face_uv(vec2<f32>(id.xy) + subtexel, size.x);
            let area = cube_jacobian(uv);
            sum += area * textureSampleLevel(radiance_cube, input_sampler, cube_direction(id.z, uv), 0.0).rgb;
            weight += area;
        }
    }
    textureStore(output_cube, id.xy, id.z, vec4(sum / weight, 1.0));
}

fn hammersley(index: u32, count: u32) -> vec2<f32> {
    return vec2((f32(index) + 0.5) / f32(count), f32(reverseBits(index)) * 2.3283064365386963e-10);
}

fn normal_frame(normal: vec3<f32>) -> mat3x3<f32> {
    let up = select(vec3(0.0, 0.0, 1.0), vec3(0.0, 1.0, 0.0), abs(normal.z) > 0.999);
    let tangent = normalize(cross(up, normal));
    return mat3x3(tangent, cross(normal, tangent), normal);
}

// Match each importance sample's solid angle to the local radiance texel footprint.
fn radiance_lod(direction: vec3<f32>, solid_angle: f32, face_size: f32, max_lod: f32) -> f32 {
    let axis = abs(direction);
    let major = max(axis.x, max(axis.y, axis.z));
    let texel_area = 4.0 * major * major * major / (face_size * face_size);
    return clamp(0.5 * log2(solid_angle / texel_area), 0.0, max_lod);
}

@if(!ATMOSPHERIC_IBL)
@compute @workgroup_size(8, 8)
fn project_diffuse(@builtin(global_invocation_id) id: vec3u) {
    let index = id.x + 8u * id.y;
    if index >= IRRADIANCE_TERMS { return; }
    // Integrate the area-filtered 16 x 16 mip over solid angle and apply the Lambertian kernel.
    const SIDE: u32 = 16u;
    let lod = log2(f32(textureDimensions(radiance_cube).x) / f32(SIDE));
    var sum = vec3f(0.0);
    var area = 0.0;
    for (var face = 0u; face < 6u; face += 1u) {
        for (var y = 0u; y < SIDE; y += 1u) {
            for (var x = 0u; x < SIDE; x += 1u) {
                let uv = face_uv(vec2f(f32(x), f32(y)) + 0.5, SIDE);
                let direction = normalize(cube_direction(face, uv));
                let weight = cube_jacobian(uv);
                let radiance = textureSampleLevel(radiance_cube, input_sampler, direction, lod).rgb;
                sum += radiance * (irradiance_basis(direction)[index] * weight);
                area += weight;
            }
        }
    }
    output_irradiance[index] = vec4f(sum * (4.0 * PI * irradiance_band_weight(index) / area), 0.0);
}

fn ggx_half_vector(xi: vec2<f32>, alpha_squared: f32) -> vec3<f32> {
    let cos_theta = sqrt((1.0 - xi.x) / (1.0 + (alpha_squared - 1.0) * xi.x));
    let sin_theta = sqrt(max(1.0 - cos_theta * cos_theta, 0.0));
    let phi = IBL_TAU * xi.y;
    return vec3(sin_theta * cos(phi), sin_theta * sin(phi), cos_theta);
}

@if(!ATMOSPHERIC_IBL)
@compute @workgroup_size(8, 8)
fn prefilter_specular(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(output_cube);
    if any(id.xy >= size) { return; }
    let uv = face_uv(vec2<f32>(id.xy) + 0.5, size.x);
    let basis = normal_frame(normalize(cube_direction(id.z, uv)));
    let source_side = f32(textureDimensions(radiance_cube).x);
    let max_lod = f32(textureNumLevels(radiance_cube) - 1u);
    let roughness = log2(source_side / f32(size.x)) / max_lod;
    let alpha = roughness * roughness;
    let alpha_squared = alpha * alpha;
    let sample_count = select(256u, 128u, roughness < 0.3);
    var sum = vec3(0.0);
    var weight = 0.0;
    // The split-sum prefilter assumes V=N. In this case the reflected-direction PDF is D/4.
    for (var i = 0u; i < sample_count; i += 1u) {
        let h = ggx_half_vector(hammersley(i, sample_count), alpha_squared);
        let local_light = reflect(vec3(0.0, 0.0, -1.0), h);
        if local_light.z > 0.0 {
            let direction = basis * local_light;
            let denominator = (h.z * alpha_squared - h.z) * h.z + 1.0;
            let distribution = alpha_squared / (PI * denominator * denominator);
            let solid_angle = 4.0 / (f32(sample_count) * distribution);
            let lod = radiance_lod(direction, solid_angle, source_side, max_lod);
            sum += textureSampleLevel(radiance_cube, input_sampler, direction, lod).rgb * local_light.z;
            weight += local_light.z;
        }
    }
    textureStore(output_cube, id.xy, id.z, vec4(sum / weight, 1.0));
}

// Sample the GGX visible normal distribution by projecting a disk in stretched view space.
fn ggx_visible_half(xi: vec2<f32>, view: vec3<f32>, alpha: f32) -> vec3<f32> {
    let stretched = normalize(vec3(alpha * view.xy, view.z));
    let tangent = normalize(vec3(-stretched.y, stretched.x, 0.0));
    let bitangent = cross(stretched, tangent);
    let r = sqrt(xi.x);
    let phi = IBL_TAU * xi.y;
    let x = r * cos(phi);
    let y = mix(sqrt(1.0 - x * x), r * sin(phi), 0.5 * (1.0 + stretched.z));
    let normal = x * tangent + y * bitangent + sqrt(max(1.0 - x * x - y * y, 0.0)) * stretched;
    return normalize(vec3(alpha * normal.xy, max(0.0, normal.z)));
}

@if(!ATMOSPHERIC_IBL)
@compute @workgroup_size(8, 8)
fn integrate_brdf(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= vec2u(BRDF_LUT_SIZE)) { return; }
    let uv = (vec2<f32>(id.xy) + 0.5) / f32(BRDF_LUT_SIZE);
    let no_v = uv.x;
    let alpha = uv.y * uv.y;
    let alpha_squared = alpha * alpha;
    let view = vec3(sqrt(1.0 - no_v * no_v), 0.0, no_v);
    let smith_v = sqrt(no_v * no_v * (1.0 - alpha_squared) + alpha_squared);
    const SAMPLE_COUNT: u32 = 512u;
    var result = vec2(0.0);
    var sheen = 0.0;
    let sheen_roughness = max(uv.y, 0.07);
    let inverse_alpha = 1.0 / (sheen_roughness * sheen_roughness);
    let sheen_smith = charlie_smith(sheen_roughness);
    let view_lambda = charlie_lambda(no_v, sheen_smith);
    for (var i = 0u; i < SAMPLE_COUNT; i += 1u) {
        let xi = hammersley(i, SAMPLE_COUNT);
        let h = ggx_visible_half(xi, view, alpha);
        let light = reflect(-view, h);
        if light.z > 0.0 {
            let no_l = light.z;
            let vo_h = clamp(dot(view, h), 0.0, 1.0);
            let smith_l = sqrt(no_l * no_l * (1.0 - alpha_squared) + alpha_squared);
            // After visible-normal importance sampling, the height-correlated Smith weight is G2/G1(V).
            let visibility = no_l * (no_v + smith_v) / (no_l * smith_v + no_v * smith_l);
            let fresnel = pow(1.0 - vo_h, 5.0);
            result += visibility * vec2(1.0 - fresnel, fresnel);
        }
        // Sample D(h) * NoH with reflection Jacobian 4 * VoH.
        // The integrand's NoL cancels Smith visibility's 4 * NoL * NoV denominator.
        let sin_theta = pow(xi.x, 1.0 / (2.0 + inverse_alpha));
        let no_h = sqrt(max(1.0 - sin_theta * sin_theta, 0.0));
        let phi = IBL_TAU * xi.y;
        let charlie_half = vec3f(sin_theta * cos(phi), sin_theta * sin(phi), no_h);
        let vo_h = dot(view, charlie_half);
        let no_l = 2.0 * vo_h * no_h - no_v;
        if no_l > 0.0 && no_h > 0.0 {
            let masking = charlie_masking(no_l, view_lambda, sheen_smith);
            sheen += masking * vo_h / (no_h * no_v);
        }
    }
    let ggx = pack2x16unorm(result / f32(SAMPLE_COUNT));
    let charlie = pack2x16unorm(vec2f(sheen / f32(SAMPLE_COUNT), 0.0));
    output_brdf[id.y * BRDF_LUT_SIZE + id.x] = vec2u(ggx, charlie);
}
