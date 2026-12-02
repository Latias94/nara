public const PI: f32 = 3.14159265359;

public fn unit(v: vec3<f32>, fallback: vec3<f32>) -> vec3<f32> {
    let scale = max(abs(v.x), max(abs(v.y), abs(v.z)));
    if scale > 0.0 && scale < 3.4028235e38 {
        return normalize(v / scale);
    }
    return fallback;
}
