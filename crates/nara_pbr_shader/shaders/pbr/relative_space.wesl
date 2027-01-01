// The CPU inverse projection already uses the raster origin. Its homogeneous
// depth column is the perspective eye, including any local projection offset.
fn relative_eye(clip_to_relative: mat4x4f) -> vec4f {
    let eye = clip_to_relative[2];
    if eye.w == 0.0 { return vec4f(0.0); }
    return vec4f(eye.xyz / eye.w, 1.0);
}

// Persistent draw tables and particle births are shared across views. Subtract
// whole cells as signed integers before combining the fractional meters and the
// separately uploaded low parts. Use larger power-of-two cells only beyond
// 2^30 meters so opposite signs cannot overflow the signed cell difference.
fn cell_difference(high: vec3f, origin_high: vec3f) -> vec3f {
    let point = modf(high);
    let origin = modf(origin_high);
    let cells = vec3i(point.whole) - vec3i(origin.whole);
    return vec3f(cells) + (point.fract - origin.fract);
}

fn relative_translation(high: vec3f, origin_high: vec3f, residual: vec3f) -> vec3f {
    let magnitude = max(abs(high), abs(origin_high));
    if any(magnitude >= vec3f(1073741824.0)) {
        let shift = max(frexp(magnitude).exp - vec3i(30), vec3i(0));
        let delta = cell_difference(ldexp(high, -shift), ldexp(origin_high, -shift));
        return ldexp(delta, shift) + residual;
    }
    return cell_difference(high, origin_high) + residual;
}
