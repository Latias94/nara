// Closest point on the first quadrant arc, parameterized by its normal.
fn ellipse_distance(p: vec2f, radii: vec2f) -> f32 {
    let a = max(radii, vec2f(1e-6));
    let q = abs(p);
    var lo = 0.0;
    var hi = 1.570796327;
    for (var i = 0; i < 16; i++) {
        let t = 0.5 * (lo + hi);
        let u = vec2f(cos(t), sin(t));
        if dot(a * u - q, a * vec2f(-u.y, u.x)) < 0.0 {
            lo = t;
        } else {
            hi = t;
        }
    }
    let t = 0.5 * (lo + hi);
    let d = length(q - a * vec2f(cos(t), sin(t)));
    return select(d, -d, length(q / a) < 1.0);
}

fn primitive_distance(p: vec2f) -> f32 {
    let spec = material_parameters.primitive;
    let a = max(spec.yz, vec2f(0.0));
    switch u32(spec.x) {
        case 0u: { return length(p) - a.x; }
        case 1u: { return ellipse_distance(p, a); }
        case 2u: {
            let corners = material_parameters.corners;
            let pair = select(corners.xy, corners.wz, p.y > 0.0);
            let r = clamp(select(pair.x, pair.y, p.x > 0.0), 0.0, min(a.x,a.y));
            let q = abs(p) - a + vec2f(r);
            return length(max(q,vec2f(0.0))) + min(max(q.x,q.y),0.0) - r;
        }
        case 3u: { return length(vec2f(max(abs(p.x) - a.x, 0.0), p.y)) - a.y; }
        case 4u: { return max(length(p) - a.x, a.y - length(p)); }
        default: {
            // Fold into a half sector from the top vertex to the next notch.
            let half_angle = 3.141592654 / spec.w;
            let theta = atan2(p.x, select(-p.y, 1.0, all(p == vec2f(0.0))));
            let angle = abs(theta - 2.0 * half_angle * round(theta / (2.0 * half_angle)));
            let q = length(p) * vec2f(cos(angle),sin(angle)) - vec2f(a.x,0.0);
            let inner = select(a.x * cos(half_angle), min(a.y,a.x), spec.x == 6.0);
            let edge = inner * vec2f(cos(half_angle),sin(half_angle)) - vec2f(a.x,0.0);
            let d = length(q - edge * saturate(dot(q,edge) / max(dot(edge,edge),1e-12)));
            return select(d,-d,edge.x*q.y > edge.y*q.x);
        }
    }
}

fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {
    let d = primitive_distance((uv - vec2f(0.5)) * material_parameters.extent);
    let aa = max(1e-6, 0.5 * fwidth(d) * max(1.0, material_parameters.softness));
    let outer = d - max(material_parameters.stroke_width, 0.0);
    let fill = 1.0 - smoothstep(-aa, aa, d);
    let cover = 1.0 - smoothstep(-aa, aa, outer);
    let radius = material_parameters.glow_radius;
    let glow = select(0.0, 1.0 - smoothstep(0.0, max(radius,1e-6), outer), radius > 0.0);
    let f = material_parameters.fill_color;
    let s = material_parameters.stroke_color;
    let g = material_parameters.glow_color;
    let weights = vec3f(fill * f.a, (cover-fill) * s.a, (1.0-cover) * glow * g.a);
    let alpha = dot(weights,vec3f(1.0));
    let rgb = f.rgb * weights.x + s.rgb * weights.y + g.rgb * weights.z;
    return sampled * tint * vec4f(rgb / max(alpha,1e-6), alpha);
}
