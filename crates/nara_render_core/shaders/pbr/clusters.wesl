import package::pbr::bindings::view;
import package::pbr::cluster_grid::cluster_cell;

@group(0) @binding(13) var<storage, read> light_clusters: array<u32>;

fn cluster_index(pixel: vec2f, world: vec3f) -> u32 {
    return cluster_cell(pixel, world, view.cluster);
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
