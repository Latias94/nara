import package::pbr::bindings::view;

@group(0) @binding(13) var<storage, read> light_clusters: array<u32>;

fn cluster_index(pixel: vec2f, world: vec3f) -> u32 {
    let cell = vec2u(clamp((pixel - view.cluster.pixels.xy) * view.cluster.pixels.zw,
        vec2f(0.0), vec2f(15.0, 8.0)));
    let distance = max(dot(world - view.cluster.near.xyz, view.cluster.depth.xyz), 0.0);
    let slice = u32(min(log2(1.0 + distance / view.cluster.near.w) * view.cluster.depth.w, 23.0));
    return (slice * 9u + cell.y) * 16u + cell.x;
}

fn cluster_lights(pixel: vec2f, world: vec3f) -> vec2u {
    if view.counts.x == view.counts.w {
        return vec2u(0u);
    }
    let index = cluster_index(pixel, world);
    return vec2u(light_clusters[index], light_clusters[index + 1u]);
}

fn clustered_light_index(index: u32, start: u32) -> u32 {
    if index < view.counts.w {
        return index;
    }
    return light_clusters[start + index - view.counts.w];
}
