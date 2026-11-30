import package::pbr::bindings::{DrawData, REFLECTED_SKIN, Vertex, joints};

// Normalized linear blend of the palette entries available to this vertex. A missing pose or
// vertex with no usable influences uses the bind pose.
fn skin(vertex: Vertex, draw: DrawData) -> mat4x4<f32> {
    var blend = mat4x4<f32>();
    var weight_sum = 0.0;
    if draw.skin_count != 0u {
        // The CPU stores one shared pose for every vertex when the draw has a uniform reflection.
        if (draw.flags & REFLECTED_SKIN) != 0u {
            return joints[draw.skin_offset];
        }
        for (var i = 0u; i < 4u; i += 1u) {
            let joint = vertex.joint_indices[i];
            let weight = vertex.weights[i];
            if weight > 0.0 && joint < draw.skin_count {
                blend += joints[draw.skin_offset + joint] * weight;
                weight_sum += weight;
            }
        }
    }
    if weight_sum > 0.0 {
        return blend * (1.0 / weight_sum);
    }
    return mat4x4<f32>(
        vec4(1.0, 0.0, 0.0, 0.0), vec4(0.0, 1.0, 0.0, 0.0),
        vec4(0.0, 0.0, 1.0, 0.0), vec4(0.0, 0.0, 0.0, 1.0),
    );
}
