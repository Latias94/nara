struct GeometryOutput {
    @builtin(position) clip: vec4f,
    @location(0) color: vec4f,
    @location(1) @interpolate(linear) edge: vec2f,
    @location(2) @interpolate(flat) dim_alpha: f32,
}

@vertex
fn vs_geometry(
    @location(0) clip: vec4f,
    @location(1) color: vec4f,
    @location(2) edge: vec2f,
    @location(3) dim_alpha: f32,
) -> GeometryOutput {
    return GeometryOutput(clip, color, edge, dim_alpha);
}

fn stroke_coverage(distance: f32, width: f32) -> f32 {
    return clamp(width * 0.5 + 0.5 - abs(distance), 0.0, min(width, 1.0));
}

@fragment
fn fs_visible(vertex: GeometryOutput) -> @location(0) vec4f {
    return vertex.color * stroke_coverage(vertex.edge.x, vertex.edge.y);
}

@fragment
fn fs_occluded(vertex: GeometryOutput) -> @location(0) vec4f {
    return vertex.color * (vertex.dim_alpha * stroke_coverage(vertex.edge.x, vertex.edge.y));
}

struct GridOutput {
    @builtin(position) clip: vec4f,
    @location(0) @interpolate(flat) plane: vec3f,
    @location(1) @interpolate(flat) plane_dx: vec4f,
    @location(2) @interpolate(flat) plane_dy: vec4f,
    @location(3) @interpolate(flat) anchor: vec4f,
    @location(4) @interpolate(flat) spacing_fade: vec4f,
    @location(5) @interpolate(flat) widths: vec4f,
    @location(6) @interpolate(flat) minor: vec4f,
    @location(7) @interpolate(flat) major: vec4f,
    @location(8) @interpolate(flat) x_axis: vec4f,
    @location(9) @interpolate(flat) z_axis: vec4f,
}

@vertex
fn vs_grid(
    @location(0) clip: vec4f,
    @location(1) plane: vec4f,
    @location(2) plane_dx: vec4f,
    @location(3) plane_dy: vec4f,
    @location(4) anchor: vec4f,
    @location(5) spacing_fade: vec4f,
    @location(6) widths: vec4f,
    @location(7) minor: vec4f,
    @location(8) major: vec4f,
    @location(9) x_axis: vec4f,
    @location(10) z_axis: vec4f,
) -> GridOutput {
    return GridOutput(clip, plane.xyz, plane_dx, plane_dy, anchor, spacing_fade, widths, minor, major, x_axis, z_axis);
}

fn finite(value: vec4f) -> bool {
    return all((bitcast<vec4u>(value) & vec4u(0x7fffffffu)) < vec4u(0x7f800000u));
}

fn grid_axis_coverage(ground: f32, pixel: f32, spacing: f32, width: f32) -> f32 {
    if width <= 0.0 || spacing <= 0.0 || pixel >= spacing * 0.5 {
        return 0.0;
    }
    let cell = ground / spacing + 0.5;
    if (bitcast<u32>(cell) & 0x7fffffffu) >= 0x7f800000u {
        return 0.0;
    }
    let distance = (fract(cell) - 0.5) * spacing / pixel;
    let resolved = 1.0 - smoothstep(spacing * 0.25, spacing * 0.5, pixel);
    return stroke_coverage(distance, width) * resolved;
}

fn grid_coverage(ground: vec2f, pixel: vec2f, spacing: f32, width: f32) -> f32 {
    return max(
        grid_axis_coverage(ground.x, pixel.x, spacing, width),
        grid_axis_coverage(ground.y, pixel.y, spacing, width),
    );
}

fn over(front: vec4f, back: vec4f) -> vec4f {
    return front + back * (1.0 - front.a);
}

@fragment
fn fs_grid(vertex: GridOutput) -> @location(0) vec4f {
    let offset = vertex.clip.xy - vec2f(vertex.plane_dx.w, vertex.plane_dy.w);
    let h = vertex.plane + vertex.plane_dx.xyz * offset.x + vertex.plane_dy.xyz * offset.y;
    if !finite(vec4f(h, 0.0)) || abs(h.z) <= 1.0e-7 {
        return vec4f(0.0);
    }
    let relative = h.xy / h.z;
    let radius = vertex.spacing_fade.w;
    let distance = relative / radius;
    if !finite(vec4f(distance, 0.0, 0.0)) || any(abs(distance) >= vec2f(1.0)) {
        return vec4f(0.0);
    }

    var incidence = vertex.anchor.w;
    if incidence < 0.0 {
        let ray = vec3f(relative, vertex.anchor.z);
        let scale = max(max(abs(ray.x), abs(ray.y)), max(ray.z, 0.0001));
        incidence = (ray.z / scale) / max(length(ray / scale), 0.0001 / scale);
    }
    let grazing = smoothstep(0.01, 0.04, incidence);
    let fade = grazing * (1.0 - smoothstep(vertex.spacing_fade.z / radius, 1.0, length(distance)));
    if fade <= 0.0 {
        return vec4f(0.0);
    }

    // Differentiate the projective divide at this pixel. Helper lanes across the horizon
    // can have unbounded ground coordinates and never contribute to this footprint.
    let dx = (vertex.plane_dx.xy - relative * vertex.plane_dx.z) / h.z;
    let dy = (vertex.plane_dy.xy - relative * vertex.plane_dy.z) / h.z;
    if !finite(vec4f(dx, dy)) {
        return vec4f(0.0);
    }
    let scale = max(max(abs(dx), abs(dy)), vec2f(0.000001));
    let sx = dx / scale;
    let sy = dy / scale;
    let pixel = max(scale * sqrt(sx * sx + sy * sy), vec2f(0.000001));
    let ground = vertex.anchor.xy + relative;
    if !finite(vec4f(ground, pixel)) {
        return vec4f(0.0);
    }

    let minor = vertex.minor * grid_coverage(ground, pixel, vertex.spacing_fade.x, vertex.widths.x);
    let major = vertex.major * grid_coverage(ground, pixel, vertex.spacing_fade.y, vertex.widths.y);
    let x_axis = vertex.x_axis * stroke_coverage(ground.y / pixel.y, vertex.widths.z);
    let z_axis = vertex.z_axis * stroke_coverage(ground.x / pixel.x, vertex.widths.w);
    let color = over(z_axis, over(x_axis, over(major, minor))) * fade;
    return select(vec4f(0.0), color, finite(color));
}
