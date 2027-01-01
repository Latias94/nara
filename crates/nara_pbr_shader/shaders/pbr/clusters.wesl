import package::pbr::bindings::{cluster_words, view};
import package::pbr::cluster_grid::cluster_cell;

fn cluster_index(pixel: vec2f, relative: vec3f) -> u32 {
    return cluster_cell(pixel, relative, view.cluster);
}

fn cluster_lights(pixel: vec2f, relative: vec3f) -> vec2u {
    if view.counts.x == view.counts.w {
        return vec2u(0u);
    }
    let index = cluster_index(pixel, relative);
    return vec2u(cluster_words[index], cluster_words[index + 1u]);
}

fn clustered_light_index(index: u32, start: u32) -> u32 {
    if index < view.counts.w {
        return index;
    }
    return cluster_words[start + (index - view.counts.w)];
}
