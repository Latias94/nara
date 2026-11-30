import package::pbr::bindings::{Vertex, morph_words};

const MORPH_SPARSE: u32 = 0x80000000u;

fn morph_vector(offset: u32) -> vec3f {
    return bitcast<vec3f>(vec3u(morph_words[offset], morph_words[offset + 1u], morph_words[offset + 2u]));
}

fn morph_delta(mesh: u32, header: u32, vertex: u32) -> vec3f {
    let tagged_count = morph_words[header + 1u];
    let count = tagged_count & ~MORPH_SPARSE;
    if count == 0u {
        return vec3f(0.0);
    }
    let start = mesh + morph_words[header];
    if (tagged_count & MORPH_SPARSE) == 0u {
        if vertex < count {
            return morph_vector(start + vertex * 3u);
        }
        return vec3f(0.0);
    }

    // Sparse index rows are stored in increasing source vertex order.
    var low = 0u;
    var high = count;
    while low < high {
        let middle = low + (high - low) / 2u;
        let offset = start + middle * 4u;
        let index = morph_words[offset];
        if index == vertex {
            return morph_vector(offset + 1u);
        }
        if index < vertex {
            low = middle + 1u;
        } else {
            high = middle;
        }
    }
    return vec3f(0.0);
}

fn morph_vertex(base: Vertex, index: u32, morph: vec4u, with_directions: bool) -> Vertex {
    var vertex = base;
    for (var morph_index = 0u; morph_index < morph.z; morph_index += 1u) {
        let weight = bitcast<f32>(morph_words[morph.y + morph_index]);
        if weight == 0.0 {
            continue;
        }
        let header = morph.x + morph_index * 6u;
        vertex.position += weight * morph_delta(morph.x, header, index);
        if with_directions {
            vertex.normal += weight * morph_delta(morph.x, header + 2u, index);
            vertex.tangent = vec4f(vertex.tangent.xyz + weight * morph_delta(morph.x, header + 4u, index), vertex.tangent.w);
        }
    }
    return vertex;
}
