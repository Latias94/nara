fn row(matrix: mat4x4f, index: u32) -> vec4f {
    return vec4f(matrix[0][index], matrix[1][index], matrix[2][index], matrix[3][index]);
}

fn outside_frustum(minimum: vec3f, maximum: vec3f, matrix: mat4x4f) -> bool {
    let col_x = row(matrix, 0u);
    let col_y = row(matrix, 1u);
    let col_z = row(matrix, 2u);
    let col_w = row(matrix, 3u);
    // WebGPU clip volume is -w <= x,y <= w and 0 <= z <= w.
    let planes = array(col_w + col_x, col_w - col_x, col_w + col_y, col_w - col_y, col_z, col_w - col_z);
    let center = minimum * 0.5 + maximum * 0.5;
    let half_size = maximum * 0.5 - minimum * 0.5;
    let sphere_radius = length(half_size);
    for (var plane_index = 0u; plane_index < 6u; plane_index++) {
        let plane = planes[plane_index];
        let normal = plane.xyz;
        let distance = dot(normal, center) + plane.w;
        let tolerance = 1e-6 * (dot(abs(normal), abs(center) + half_size) + abs(plane.w) + 1.0);
        if distance + sphere_radius * length(normal) < -tolerance { return true; }
        if distance + dot(abs(normal), half_size) < -tolerance { return true; }
    }
    return false;
}

fn too_small_on_screen(minimum: vec3f, maximum: vec3f, matrix: mat4x4f, viewport: vec2f, min_pixels: f32) -> bool {
    if min_pixels <= 0.0 {
        return false;
    }
    let row3 = row(matrix, 3u);
    if dot(row3.xyz, row3.xyz) <= 1e-12 {
        let w = abs(row3.w);
        if !(w > 1e-5) {
            return false;
        }
        let half = maximum * 0.5 - minimum * 0.5;
        let px_x = dot(abs(row(matrix, 0u).xyz), half) * viewport.x / w;
        let px_y = dot(abs(row(matrix, 1u).xyz), half) * viewport.y / w;
        return max(px_x, px_y) < min_pixels;
    }
    var ndc_min = vec2f(1e30);
    var ndc_max = vec2f(-1e30);
    for (var corner_index = 0u; corner_index < 8u; corner_index++) {
        let corner = select(minimum, maximum, (vec3u(corner_index) & vec3u(1u, 2u, 4u)) != vec3u(0u));
        let clip_pos = matrix * vec4f(corner, 1.0);
        if !(clip_pos.w > 1e-5) {
            return false;
        }
        let ndc = clip_pos.xy / clip_pos.w;
        ndc_min = min(ndc_min, ndc);
        ndc_max = max(ndc_max, ndc);
    }
    let span = (ndc_max - ndc_min) * 0.5 * viewport;
    return max(span.x, span.y) < min_pixels;
}
