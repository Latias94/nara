import package::core::math::{PI, unit};

// Host layout is AtmosphereParams in nara_render_3d.
struct AtmosphereParams {
    sun: vec4f,
    sun_light: vec4f,
    moon: vec4f,
    moon_light: vec4f,
    rayleigh_mie: vec4f,
    ozone_anisotropy: vec4f,
    ground_turbidity: vec4f,
    // Synodic phase, horizon haze, star intensity, and exposure in stops.
    appearance: vec4f,
};

struct Scattering {
    rayleigh: vec3f,
    mie: f32,
    ozone: vec3f,
    anisotropy: f32,
};

const MAX_SKY_RADIANCE: f32 = 65504.0;

// Approximate the integrated columns at sea level with three effective spherical scale heights.
// The curved shell keeps the horizon finite and admits longer paths through lower aerosol layers.
fn atmospheric_air_mass(up: f32) -> vec3f {
    let y = clamp(up, 0.0, 1.0);
    let curvature = vec3f(0.006, 0.0015, 0.02);
    return (sqrt(1.0 + curvature) + 1.0) / (sqrt(y * y + curvature) + y);
}

fn atmospheric_depth(scatter: Scattering, column: vec3f) -> vec3f {
    return scatter.rayleigh * column.x + scatter.mie * column.y + scatter.ozone * column.z;
}

fn body_scattering(
    ray: vec3f, body: vec3f, scatter: Scattering, molecular: vec3f, aerosol: f32,
) -> vec3f {
    let cosine = clamp(dot(ray, body), -1.0, 1.0);
    let phase_r = 3.0 * (1.0 + cosine * cosine) / (16.0 * PI);
    let g = scatter.anisotropy;
    let distance = max(1.0 + g * g - 2.0 * g * cosine, 0.0025);
    // Cornette-Shanks normalizes the forward Mie lobe while retaining its angular shape.
    let phase_m = 3.0 * (1.0 - g * g) * (1.0 + cosine * cosine)
        / (8.0 * PI * (2.0 + g * g) * distance * sqrt(distance));
    // The scattering path sees a partial column from its representative altitude. Denser
    // aerosols fall off faster with altitude than molecules or the ozone layer.
    let column = atmospheric_air_mass(body.y) * vec3f(0.55, 0.30, 0.70);
    return (molecular * phase_r + aerosol * phase_m) * exp(-atmospheric_depth(scatter, column));
}

// This broad-sky integral is also evaluated on the CPU for lighting and fog.
fn atmosphere_diffuse(
    ray: vec3f, sky: AtmosphereParams, scatter: Scattering, moon_fraction: f32,
) -> vec3f {
    let column = atmospheric_air_mass(ray.y);
    let tau = atmospheric_depth(scatter, column);
    let integral = select(1.0 - 0.5 * tau, (1.0 - exp(-tau)) / max(tau, vec3f(0.001)), tau > vec3f(0.001));
    let molecular = scatter.rayleigh * column.x;
    let aerosol = scatter.mie * column.y;
    // Upper layers receive sunlight while the observer is in Earth's shadow.
    let sun = body_scattering(ray, sky.sun.xyz, scatter, molecular, aerosol)
        * sky.sun_light.rgb * (sky.sun_light.w * smoothstep(-0.22, 0.0, sky.sun.y));
    let moon = body_scattering(ray, sky.moon.xyz, scatter, molecular, aerosol)
        * sky.moon_light.rgb * (sky.moon_light.w * moon_fraction * smoothstep(-0.055, 0.025, sky.moon.y));
    return (sun + moon) * integral + vec3f(0.00009, 0.00016, 0.00035);
}

fn disk_coverage(distance: f32, radius: f32, texel_angle: f32) -> f32 {
    let width = clamp(texel_angle * 0.5, 0.00001, radius * 0.65);
    return 1.0 - smoothstep(radius - width, radius + width, distance);
}

fn atmosphere_disks(
    ray: vec3f, sky: AtmosphereParams, scatter: Scattering, phase_angle: f32, texel_angle: f32,
) -> vec3f {
    var result = vec3f(0.0);
    let sun_radius = sin(sky.sun.w);
    let sun_distance = length(cross(ray, sky.sun.xyz));
    if dot(ray, sky.sun.xyz) > 0.0 && sun_distance < 1.65 * sun_radius && sky.sun_light.w > 0.0 {
        let coverage = disk_coverage(sun_distance, sun_radius, texel_angle);
        let inward = sun_distance / sun_radius;
        let limb = 0.40 + 0.60 * sqrt(max(0.0, 1.0 - inward * inward));
        let transmittance = exp(-atmospheric_depth(scatter, atmospheric_air_mass(sky.sun.y)));
        result += sky.sun_light.rgb * (8.0 * sky.sun_light.w * coverage * limb) * transmittance;
    }
    let moon_radius = sin(sky.moon.w);
    let moon_distance = length(cross(ray, sky.moon.xyz));
    let alignment = dot(ray, sky.moon.xyz);
    if alignment > 0.0 && moon_distance < 1.65 * moon_radius && sky.moon_light.w > 0.0 {
        let coverage = disk_coverage(moon_distance, moon_radius, texel_angle);
        let offset = (ray - sky.moon.xyz * alignment) / moon_radius;
        let normal = offset - sky.moon.xyz * sqrt(max(0.0, 1.0 - dot(offset, offset)));
        let up = select(vec3f(0.0, 1.0, 0.0), vec3f(1.0, 0.0, 0.0), abs(sky.moon.y) > 0.99);
        let toward_sun = sky.sun.xyz - dot(sky.sun.xyz, sky.moon.xyz) * sky.moon.xyz;
        let tangent = unit(toward_sun, normalize(cross(up, sky.moon.xyz)));
        // Light the visible normal of a sphere with the requested Sun-Moon elongation.
        let light = tangent * abs(sin(phase_angle)) + sky.moon.xyz * cos(phase_angle);
        let illuminated = max(0.0, dot(normal, light));
        let transmittance = exp(-atmospheric_depth(scatter, atmospheric_air_mass(sky.moon.y)));
        result += sky.moon_light.rgb * (4.0 * sky.moon_light.w * illuminated * coverage) * transmittance;
    }
    return result;
}

fn star_hash(cell: vec3i) -> u32 {
    let bits = bitcast<vec3u>(cell);
    var hash = (bits.x * 1597334677u) ^ (bits.y * 3812015801u) ^ (bits.z * 2798796415u);
    hash = (hash ^ (hash >> 16u)) * 2246822519u;
    hash = (hash ^ (hash >> 13u)) * 3266489917u;
    return hash ^ (hash >> 16u);
}

fn atmosphere_stars(ray: vec3f, sky: AtmosphereParams, scatter: Scattering, texel_angle: f32) -> vec3f {
    let visibility = 1.0 - smoothstep(-0.23, -0.035, sky.sun.y);
    if sky.appearance.z <= 0.0 || visibility <= 0.0 { return vec3f(0.0); }
    // A grid over unit directions avoids the pole singularities of a longitude/latitude map.
    const GRID: f32 = 112.0;
    let point = ray * GRID;
    let hash = star_hash(vec3i(floor(point)));
    let variation = f32(hash & 255u) / 255.0;
    if variation < 0.92 { return vec3f(0.0); }
    let center = vec3f(f32((hash >> 8u) & 255u), f32((hash >> 16u) & 255u), f32(hash >> 24u));
    let dist = length(fract(point) - (0.24 + 0.52 * center / 255.0));
    let radius = mix(0.12, 0.21, (variation - 0.92) / 0.08);
    let footprint = max(radius, texel_angle * GRID * 0.5);
    let coverage = 1.0 - smoothstep(0.04, min(footprint, 0.24), dist);
    let flux = (radius / footprint) * (radius / footprint);
    let tint = mix(vec3f(0.70, 0.83, 1.0), vec3f(1.0, 0.85, 0.63), center.x / 255.0);
    let extinction = exp(-atmospheric_depth(scatter, atmospheric_air_mass(ray.y)));
    let moon_occludes = dot(ray, sky.moon.xyz) > 0.0 && length(cross(ray, sky.moon.xyz)) < sin(sky.moon.w);
    return select(tint * (visibility * sky.appearance.z * variation * flux * coverage) * extinction, vec3f(0.0), moon_occludes);
}

fn atmospheric_sky(ray: vec3f, sky: AtmosphereParams, texel_angle: f32) -> vec3f {
    let scatter = Scattering(
        sky.rayleigh_mie.xyz,
        sky.rayleigh_mie.w * sky.ground_turbidity.w * (1.0 + sky.appearance.y),
        sky.ozone_anisotropy.xyz,
        sky.ozone_anisotropy.w,
    );
    let phase_angle = (2.0 * PI) * sky.appearance.x;
    let moon_fraction = 0.5 * (1.0 - cos(phase_angle));
    // Lambertian bounce from the ground, with direct and diffuse incident illumination.
    let sun_irradiance = sky.sun_light.rgb * (sky.sun_light.w * max(sky.sun.y, 0.0))
        * exp(-atmospheric_depth(scatter, atmospheric_air_mass(sky.sun.y)));
    let moon_irradiance = sky.moon_light.rgb * (sky.moon_light.w * moon_fraction * max(sky.moon.y, 0.0))
        * exp(-atmospheric_depth(scatter, atmospheric_air_mass(sky.moon.y)));
    let exposure = exp2(sky.appearance.w);
    var result = vec3f(0.0);
    if ray.y < 0.0 {
        let zenith = atmosphere_diffuse(vec3f(0.0, 1.0, 0.0), sky, scatter, moon_fraction);
        result = sky.ground_turbidity.rgb * ((sun_irradiance + moon_irradiance) / PI + zenith * 0.45);
        // A narrow aerial-perspective transition softens the ground silhouette.
        if ray.y > -0.045 {
            result = mix(result, atmosphere_diffuse(ray, sky, scatter, moon_fraction), smoothstep(-0.045, 0.0, ray.y));
        }
    } else {
        result = atmosphere_diffuse(ray, sky, scatter, moon_fraction)
            + atmosphere_disks(ray, sky, scatter, phase_angle, texel_angle)
            + atmosphere_stars(ray, sky, scatter, texel_angle);
    }
    return min(result * exposure, vec3f(MAX_SKY_RADIANCE));
}
