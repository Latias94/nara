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
    // Cosine and sine of local sidereal angle, then cosine and sine of latitude.
    celestial_frame: vec4f,
    // Galactic intensity, cirrus coverage, and the wrapped XZ cirrus wind offset.
    sky_layers: vec4f,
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

// The point filter deposits integrated disk radiance over the angular footprint.
// point_density is the texel's reconstruction weight divided by its solid angle.
struct DiskFilter {
    point_density: f32,
    point_fraction: f32,
};

fn disk_point_fraction(radius: f32, texel_angle: f32) -> f32 {
    return 1.0 - smoothstep(0.35, 1.2, sin(radius) / max(texel_angle, 0.000001));
}

fn disk_solid_angle(radius: f32) -> f32 {
    let half_chord = sin(radius * 0.5);
    return 4.0 * PI * half_chord * half_chord;
}

fn pixel_disk_filter(ray: vec3f, body: vec4f, dx: vec3f, dy: vec3f, texel_angle: f32) -> DiskFilter {
    let point = disk_point_fraction(body.w, texel_angle);
    let alignment = dot(ray, body.xyz);
    if point == 0.0 || alignment <= 0.0 || length(cross(ray, body.xyz)) >= 2.0 * texel_angle {
        return DiskFilter(0.0, point);
    }
    let right = cross(dy, ray);
    let down = cross(ray, dx);
    let area = dot(dx, right);
    if abs(area) < 0.000000000001 { return DiskFilter(0.0, 0.0); }
    let offset = vec2f(dot(body.xyz, right), dot(body.xyz, down)) / (area * alignment);
    let weight = max(vec2f(0.0), 1.0 - abs(offset));
    return DiskFilter(weight.x * weight.y / abs(area), point);
}

fn disk_coverage(distance: f32, radius: f32, texel_angle: f32) -> f32 {
    let width = clamp(texel_angle * 0.5, 0.00001, radius * 0.65);
    return 1.0 - smoothstep(radius - width, radius + width, distance);
}

fn atmosphere_disks(
    ray: vec3f, sky: AtmosphereParams, scatter: Scattering, phase_angle: f32, texel_angle: f32,
    sun_filter: DiskFilter, moon_filter: DiskFilter,
) -> vec3f {
    var result = vec3f(0.0);
    let sun_radius = sin(sky.sun.w);
    let sun_distance = length(cross(ray, sky.sun.xyz));
    if sky.sun_light.w > 0.0 && sky.sun.y > -sun_radius && dot(ray, sky.sun.xyz) > 0.0
        && (sun_distance < 1.65 * sun_radius || sun_filter.point_density > 0.0) {
        let coverage = disk_coverage(sun_distance, sun_radius, texel_angle);
        let inward = sun_distance / sun_radius;
        let limb = 0.40 + 0.60 * sqrt(max(0.0, 1.0 - inward * inward));
        // The projected disk average of sqrt(1 - r*r) is 2/3.
        let point = 0.80 * disk_solid_angle(sky.sun.w) * sun_filter.point_density;
        let emission = mix(coverage * limb, point, sun_filter.point_fraction);
        let transmittance = exp(-atmospheric_depth(scatter, atmospheric_air_mass(sky.sun.y)));
        result += sky.sun_light.rgb * (8.0 * sky.sun_light.w * emission) * transmittance;
    }
    let moon_radius = sin(sky.moon.w);
    let moon_distance = length(cross(ray, sky.moon.xyz));
    let alignment = dot(ray, sky.moon.xyz);
    if sky.moon_light.w > 0.0 && sky.moon.y > -moon_radius && alignment > 0.0
        && (moon_distance < 1.65 * moon_radius || moon_filter.point_density > 0.0) {
        let coverage = disk_coverage(moon_distance, moon_radius, texel_angle);
        let offset = (ray - sky.moon.xyz * alignment) / moon_radius;
        let normal = offset - sky.moon.xyz * sqrt(max(0.0, 1.0 - dot(offset, offset)));
        let up = select(vec3f(0.0, 1.0, 0.0), vec3f(1.0, 0.0, 0.0), abs(sky.moon.y) > 0.99);
        let toward_sun = sky.sun.xyz - dot(sky.sun.xyz, sky.moon.xyz) * sky.moon.xyz;
        let tangent = unit(toward_sun, normalize(cross(up, sky.moon.xyz)));
        let light = tangent * abs(sin(phase_angle)) + sky.moon.xyz * cos(phase_angle);
        let illuminated = max(0.0, dot(normal, light));
        // The Lambert phase law integrates the resolved crescent over the projected disk.
        let phase = abs(PI - phase_angle);
        let mean = max(0.0, (2.0 / (3.0 * PI)) * (sin(phase) + (PI - phase) * cos(phase)));
        let point = mean * disk_solid_angle(sky.moon.w) * moon_filter.point_density;
        let emission = mix(coverage * illuminated, point, moon_filter.point_fraction);
        let transmittance = exp(-atmospheric_depth(scatter, atmospheric_air_mass(sky.moon.y)));
        result += sky.moon_light.rgb * (4.0 * sky.moon_light.w * emission) * transmittance;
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

// Local axes are east (+X), up (+Y), and north (-Z). Rotate from the local meridian
// into the same equatorial frame used to calculate the sun and moon on the CPU.
fn equatorial_ray(ray: vec3f, frame: vec4f) -> vec3f {
    let meridian = ray.y * frame.z + ray.z * frame.w;
    return vec3f(meridian * frame.x - ray.x * frame.y,
        meridian * frame.y + ray.x * frame.x, ray.y * frame.w - ray.z * frame.z);
}

fn stellar_radiance(ray: vec3f, texel_angle: f32) -> vec3f {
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
    return tint * (variation * flux * coverage);
}

fn sky_lattice(cell: vec3i) -> f32 {
    return f32(star_hash(cell) & 65535u) / 65535.0;
}

fn galactic_noise(p: vec3f) -> f32 {
    let cell = vec3i(floor(p));
    let f = fract(p);
    let w = f * f * (3.0 - 2.0 * f);
    var value = 0.0;
    for (var z = 0; z <= 1; z += 1) {
        for (var y = 0; y <= 1; y += 1) {
            for (var x = 0; x <= 1; x += 1) {
                let offset = vec3i(x, y, z);
                let weight = select(1.0 - w, w, offset == vec3i(1));
                value += sky_lattice(cell + offset) * weight.x * weight.y * weight.z;
            }
        }
    }
    return value;
}

fn milky_way(ray: vec3f, texel_angle: f32) -> vec3f {
    // Equatorial J2000 Galactic north pole and center. The plane is tilted 62.87 degrees.
    const POLE: vec3f = vec3f(-0.867666, -0.198076, 0.455984);
    const CORE: vec3f = vec3f(-0.054876, -0.873437, -0.483835);
    let galactic = vec3f(dot(ray, CORE), dot(ray, cross(POLE, CORE)), dot(ray, POLE));
    let latitude = galactic.z;
    if abs(latitude) > 0.40 { return vec3f(0.0); }
    let core = pow(max(galactic.x, 0.0), 8.0);
    let latitude_squared = latitude * latitude;
    let halo = exp(-58.0 * latitude_squared) * (0.24 + 0.42 * core);
    let disk = exp(-216.0 * latitude_squared) * (0.58 + 0.88 * core);

    let p = galactic * vec3f(8.0, 8.0, 20.0) + vec3f(8.0, 3.0, -10.0);
    let coarse = galactic_noise(p);
    let knots = galactic_noise(p * 2.63 + vec3f(-2.0, 7.0, 4.0));
    let fine = galactic_noise(p * 6.11);
    let emission = 0.34 + 0.62 * coarse + 0.33 * knots + 0.11 * fine;

    let meander = (galactic_noise(vec3f(galactic.xy * 13.0, 7.25)) - 0.5) * 0.075;
    let lane_a = (latitude - meander) * 39.0;
    let lane_b = (latitude + 0.062 + 0.7 * meander) * 53.0;
    let rift = exp(-lane_a * lane_a) * (0.27 + 0.43 * knots)
        + exp(-lane_b * lane_b) * (0.15 + 0.24 * fine);
    let dust = exp(-2.7 * rift);
    let cluster_noise = galactic_noise(galactic * 121.0 + vec3f(7.1, -12.3, 4.7));
    let cluster_filter = 1.0 - smoothstep(0.004, 0.024, texel_angle);
    let clusters = disk * pow(cluster_noise, 10.0) * 0.62 * cluster_filter;
    let tint = mix(vec3f(0.59, 0.74, 1.0), vec3f(1.0, 0.77, 0.54), core * (0.65 + 0.35 * coarse));
    let edge = 1.0 - smoothstep(0.30, 0.40, abs(latitude));
    return 0.038 * edge * (tint * (halo + disk * emission * dust) + vec3f(0.85, 0.91, 1.0) * clusters);
}

fn atmosphere_night(ray: vec3f, sky: AtmosphereParams, scatter: Scattering, texel_angle: f32) -> vec3f {
    let visibility = 1.0 - smoothstep(-0.23, -0.035, sky.sun.y);
    if visibility <= 0.0 || (sky.appearance.z <= 0.0 && sky.sky_layers.x <= 0.0) {
        return vec3f(0.0);
    }
    let ray_equatorial = equatorial_ray(ray, sky.celestial_frame);
    var light = vec3f(0.0);
    if sky.appearance.z > 0.0 {
        light += stellar_radiance(ray_equatorial, texel_angle) * sky.appearance.z;
    }
    if sky.sky_layers.x > 0.0 {
        light += milky_way(ray_equatorial, texel_angle) * (sky.sky_layers.x * smoothstep(0.0, 0.045, ray.y));
    }
    var moon_transmission = 1.0;
    if dot(ray, sky.moon.xyz) > 0.0 {
        moon_transmission -= disk_coverage(length(cross(ray, sky.moon.xyz)), sin(sky.moon.w), texel_angle);
    }
    let extinction = exp(-atmospheric_depth(scatter, atmospheric_air_mass(ray.y)));
    return light * extinction * (visibility * moon_transmission);
}

fn cirrus_noise(p: vec2f, period: vec2u, seed: i32) -> f32 {
    let cell = bitcast<vec2u>(vec2i(floor(p)));
    let mask = period - 1u;
    let f = fract(p);
    let w = f * f * f * (f * (6.0 * f - 15.0) + 10.0);
    let a = sky_lattice(vec3i(vec2i(cell & mask), seed));
    let b = sky_lattice(vec3i(vec2i((cell + vec2u(1, 0)) & mask), seed));
    let c = sky_lattice(vec3i(vec2i((cell + vec2u(0, 1)) & mask), seed));
    let d = sky_lattice(vec3i(vec2i((cell + 1u) & mask), seed));
    return mix(mix(a, b, w.x), mix(c, d, w.x), w.y);
}

fn cirrus_octave(p: vec2f, period: vec2u, seed: i32, footprint: f32) -> f32 {
    let weight = 1.0 - smoothstep(0.25, 1.0, footprint * f32(max(period.x, period.y)));
    if weight <= 0.0 { return 0.5; }
    return mix(0.5, cirrus_noise(p * vec2f(period), period, seed), weight);
}

const CIRRUS_PLANET_RADIUS: f32 = 6371000.0;
// Matches the host's wrapped wind offset in AtmosphereParams.
const CIRRUS_TILE_METRES: f32 = 262144.0;

fn cirrus_shell_distance(up: f32, altitude: f32) -> f32 {
    let radial_distance = CIRRUS_PLANET_RADIUS * up;
    let gap = altitude * (2.0 * CIRRUS_PLANET_RADIUS + altitude);
    return gap / (sqrt(radial_distance * radial_distance + gap) + radial_distance);
}

fn cirrus_light(ray: vec3f, body: vec4f, light: vec4f, up: f32, scatter: Scattering) -> vec3f {
    let cosine = dot(ray, body.xyz);
    let forward = 0.09 + 0.28 * pow(max(cosine, 0.0), 7.0);
    let column = atmospheric_air_mass(up) * vec3f(0.40, 0.045, 0.72);
    let transmission = exp(-atmospheric_depth(scatter, column));
    return light.rgb * transmission * (light.w * forward * smoothstep(-0.065, 0.055, up));
}

fn atmosphere_cirrus(ray: vec3f, sky: AtmosphereParams, scatter: Scattering, moon_fraction: f32, texel_angle: f32) -> vec4f {
    let coverage = sky.sky_layers.y;
    let horizon = smoothstep(0.014, 0.16, ray.y);
    if coverage <= 0.0 || horizon <= 0.0 { return vec4f(0.0); }
    let bottom = cirrus_shell_distance(ray.y, 8200.0);
    let top = cirrus_shell_distance(ray.y, 9800.0);
    let midpoint = (bottom + top) * 0.5;
    let distance_slope = CIRRUS_PLANET_RADIUS * midpoint / (midpoint + CIRRUS_PLANET_RADIUS * ray.y);
    let elevation_stretch = ray.y * midpoint + (1.0 - ray.y * ray.y) * distance_slope;
    let footprint = texel_angle * max(midpoint, elevation_stretch) * (sqrt(2.0) / CIRRUS_TILE_METRES);
    let uv = ray.xz * (midpoint / CIRRUS_TILE_METRES) - sky.sky_layers.zw;
    // A periodic shear and smoothly warped, stretched octaves trace long ice filaments.
    let shear = vec2f(uv.x + uv.y, uv.y - uv.x);
    let warp = cirrus_octave(shear, vec2u(8), 11, footprint) - 0.5;
    let p = shear + vec2f(0.025, 0.055) * warp;
    let broad = cirrus_octave(p, vec2u(8, 64), 19, footprint);
    let streak = cirrus_octave(p, vec2u(16, 128), 41, footprint);
    let fine = cirrus_octave(p, vec2u(32, 256), 27, footprint);
    let filaments = 0.58 * broad + 0.29 * streak + 0.13 * fine;
    let threshold = mix(0.80, 0.25, coverage);
    let profile = smoothstep(threshold - 0.06, threshold + 0.14, filaments) * smoothstep(0.0, 0.14, coverage);
    let slant = min((top - bottom) / 1600.0, 5.0);
    let opacity = (1.0 - exp(-profile * slant * 0.58)) * horizon;
    let shell_up = normalize(ray * midpoint + vec3f(0.0, CIRRUS_PLANET_RADIUS, 0.0));
    let sun_up = dot(shell_up, sky.sun.xyz);
    let sun_tint = mix(vec3f(1.0, 0.37, 0.19), vec3f(0.88, 0.95, 1.0), smoothstep(-0.025, 0.28, sun_up));
    let sunlight = cirrus_light(ray, sky.sun, sky.sun_light, sun_up, scatter) * sun_tint;
    let moonlight = cirrus_light(ray, sky.moon, sky.moon_light, dot(shell_up, sky.moon.xyz), scatter)
        * moon_fraction * vec3f(0.66, 0.79, 1.0);
    let column = atmospheric_air_mass(ray.y) * vec3f(0.80, 0.97, 0.45);
    let aerial = exp(-atmospheric_depth(scatter, column));
    return vec4f((sunlight + moonlight) * aerial, opacity);
}

fn atmospheric_sky(
    ray: vec3f, sky: AtmosphereParams, texel_angle: f32, sun_filter: DiskFilter, moon_filter: DiskFilter,
) -> vec3f {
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
        let cirrus = atmosphere_cirrus(ray, sky, scatter, moon_fraction, texel_angle);
        let background = atmosphere_disks(ray, sky, scatter, phase_angle, texel_angle, sun_filter, moon_filter)
            + atmosphere_night(ray, sky, scatter, texel_angle);
        result = atmosphere_diffuse(ray, sky, scatter, moon_fraction)
            + mix(background, cirrus.rgb, cirrus.a);
    }
    return min(result * exposure, vec3f(MAX_SKY_RADIANCE));
}
