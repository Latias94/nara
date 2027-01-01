public const PI: f32 = 3.14159265359;

public fn unit(v: vec3<f32>, fallback: vec3<f32>) -> vec3<f32> {
    // Floating-point max can silently discard a NaN in just one lane.
    if any((bitcast<vec3u>(v) & vec3u(0x7f800000u)) == vec3u(0x7f800000u)) { return fallback; }
    let scale = max(abs(v.x), max(abs(v.y), abs(v.z)));
    if scale > 0.0 {
        return normalize(v / scale);
    }
    return fallback;
}
