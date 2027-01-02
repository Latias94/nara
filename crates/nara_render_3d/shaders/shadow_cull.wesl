import package::frustum::{outside_frustum, too_small_on_screen};
import package::run_scan::{batch_meta, scan, inclusive_scan};

struct ShadowCullParams {
    instance_count: u32,
    command_count: u32,
    layer_count: u32,
    slots_per_layer: u32,
    camera_origin: vec3f,
    lod_distance_scale: f32,
    multi_draw: u32,
    shared_first_instance: u32,
    run_count: u32,
}

struct ShadowLayerCamera {
    clip: mat4x4f,
    origin: vec3f,
    min_texels: f32,
    resolution: vec2f,
    lod_bias: u32,
    // Only dirty layers are uploaded. Their compact index addresses args and slots.
    source_layer: u32,
}

struct ShadowInstanceBounds {
    minimum: vec3f,
    draw_slot: u32,
    maximum: vec3f,
    group_index: u32,
}

struct ShadowHostGroup {
    lod_commands: vec4u,
    lod_slot_bases: vec4u,
    lod_thresholds: vec3f,
    max_lod_flags: u32,
    // Zero means absent. The base command always precedes the proxy.
    proxy_command: u32,
    proxy_slot_base: u32,
    max_distance: f32,
    proxy_padding: f32,
}

struct ShadowDrawTemplate {
    index_count: u32,
    first_index: u32,
    base_vertex: i32,
    submesh_count: u32,
    slot_base: u32,
    surface_index_override: u32,
}

@group(0) @binding(0) var<uniform> params: ShadowCullParams;
@group(0) @binding(1) var<storage, read> layers: array<ShadowLayerCamera>;
@group(0) @binding(2) var<storage, read> bounds: array<ShadowInstanceBounds>;
@group(0) @binding(3) var<storage, read> groups: array<ShadowHostGroup>;
@group(0) @binding(4) var<storage, read> templates: array<ShadowDrawTemplate>;
// 5 u32 words per DrawIndexedIndirectArgs: [index_count, instance_count, first_index, base_vertex, first_instance].
// Legacy MDI uses the second region for counts. Shared MDI uses it for compacted commands.
@group(0) @binding(5) var<storage, read_write> indirect: array<atomic<u32>>;
@group(0) @binding(6) var<storage, read_write> draw_slots: array<vec4u>;

@compute @workgroup_size(64)
fn clear_shadow_args(@builtin(global_invocation_id) id: vec3u, @builtin(num_workgroups) wg: vec3u) {
    let flat_cmd = id.x + id.y * wg.x * 64u;
    let total_cmds = params.layer_count * params.command_count;
    if flat_cmd >= total_cmds { return; }
    let tmpl = templates[flat_cmd % params.command_count];
    let base = flat_cmd * 5u;
    atomicStore(&indirect[base], tmpl.index_count);
    atomicStore(&indirect[base + 1u], 0u);
    atomicStore(&indirect[base + 2u], tmpl.first_index);
    atomicStore(&indirect[base + 3u], bitcast<u32>(tmpl.base_vertex));
    let layer_index = flat_cmd / params.command_count;
    let first = layer_index * params.slots_per_layer + tmpl.slot_base;
    atomicStore(&indirect[base + 4u], select(0u, first, params.shared_first_instance != 0u));
    if params.multi_draw != 0u && params.shared_first_instance == 0u {
        atomicStore(&indirect[(total_cmds + flat_cmd) * 5u], 0u);
    }
}

@compute @workgroup_size(64)
fn cull_shadow(@builtin(global_invocation_id) id: vec3u, @builtin(num_workgroups) wg: vec3u) {
    let slot = id.x + id.y * wg.x * 64u;
    if slot >= params.instance_count { return; }
    let aabb = bounds[slot];
    let group = groups[aabb.group_index];
    let max_lod = group.max_lod_flags & 0xffu;

    let center = aabb.minimum * 0.5 + aabb.maximum * 0.5;
    let half_size = aabb.maximum * 0.5 - aabb.minimum * 0.5;
    let radius = length(half_size);

    for (var layer_index = 0u; layer_index < params.layer_count; layer_index++) {
        let layer = layers[layer_index];
        let is_static = ((group.max_lod_flags >> (10u + layer.source_layer)) & 1u) != 0u;
        let group_bit = select(2u, 1u, is_static);
        let anchored = (group.max_lod_flags & 0x100u) != 0u;
        let freeze_wind = u32(anchored && is_static && (layer.lod_bias & 0x800u) != 0u);
        let filter_mask = (layer.lod_bias >> 8u) & 3u;
        if filter_mask != 0u && (filter_mask & group_bit) == 0u {
            continue;
        }
        let proxy = layer.source_layer == 2u && group.proxy_command != 0u;
        let padding = vec3f(select(0.0, group.proxy_padding, proxy));
        let rel_min = (aabb.minimum - layer.origin) - padding;
        let rel_max = (aabb.maximum - layer.origin) + padding;
        if outside_frustum(rel_min, rel_max, layer.clip)
            || too_small_on_screen(rel_min, rel_max, layer.clip, layer.resolution, layer.min_texels)
        {
            continue;
        }
        var base_lod = 0u;
        if group.max_distance > 0.0 && distance(params.camera_origin, center) >= group.max_distance { continue; }
        if max_lod > 0u && params.lod_distance_scale > 0.0 {
            let freeze_lod = (layer.lod_bias & 0x400u) != 0u;
            let lod_eye = select(params.camera_origin, layer.origin, freeze_lod);
            let dist = max(distance(lod_eye, center) - radius, 0.0) * params.lod_distance_scale;
            if dist >= group.lod_thresholds.x {
                base_lod = 1u;
                if max_lod > 1u && dist >= group.lod_thresholds.y {
                    base_lod = 2u;
                    if max_lod > 2u && dist >= group.lod_thresholds.z { base_lod = 3u; }
                }
            }
        }
        let layer_lod_bias = layer.lod_bias & 0xffu;
        var effective_lod = min(max(base_lod, layer_lod_bias), max_lod);
        // A compound replacement must switch exactly when its companion stops casting,
        // even when cascade LOD bias would otherwise promote a near instance onto the impostor.
        if (group.max_lod_flags & 0x200u) != 0u && max_lod > 0u {
            let replace = distance(params.camera_origin, center) >= group.lod_thresholds[max_lod - 1u];
            effective_lod = select(min(effective_lod, max_lod - 1u), max_lod, replace);
        }
        let cmd = select(group.lod_commands[effective_lod], group.proxy_command, proxy);
        let flat_cmd = layer_index * params.command_count + cmd;
        let local_idx = atomicAdd(&indirect[flat_cmd * 5u + 1u], 1u);
        let out_slot = layer_index * params.slots_per_layer + select(group.lod_slot_bases[effective_lod], group.proxy_slot_base, proxy) + local_idx;
        draw_slots[out_slot] = vec4u(aabb.draw_slot, freeze_wind, 0u, templates[cmd].surface_index_override);
    }
}

@compute @workgroup_size(64)
fn finalize_shadow_args(@builtin(global_invocation_id) id: vec3u, @builtin(num_workgroups) wg: vec3u) {
    let flat_cmd = id.x + id.y * wg.x * 64u;
    let total_cmds = params.layer_count * params.command_count;
    if flat_cmd >= total_cmds { return; }
    let tmpl = templates[flat_cmd % params.command_count];
    if tmpl.submesh_count == 0u { return; }
    let count = atomicLoad(&indirect[flat_cmd * 5u + 1u]);
    for (var submesh = 1u; submesh < tmpl.submesh_count; submesh++) {
        atomicStore(&indirect[(flat_cmd + submesh) * 5u + 1u], count);
    }
    if params.multi_draw != 0u && params.shared_first_instance == 0u {
        atomicStore(&indirect[(total_cmds + flat_cmd) * 5u], select(0u, tmpl.submesh_count, count != 0u));
    }
}

@group(0) @binding(7) var<storage, read> runs: array<vec2u>;
// A separate dispatch layout views the finalized argument buffer as plain words.
// The atomic view at binding 5 is never bound together with this one.
@group(0) @binding(8) var<storage, read_write> commands: array<u32>;

@compute @workgroup_size(64)
fn compact_shadow_runs(@builtin(workgroup_id) id: vec3u, @builtin(num_workgroups) grid: vec3u, @builtin(local_invocation_index) lane: u32) {
    let flat = id.x + id.y * grid.x;
    if flat >= params.layer_count * params.run_count { return; }
    if lane == 0u { batch_meta = runs[flat % params.run_count]; }
    let run = workgroupUniformLoad(&batch_meta);
    let n = params.layer_count * params.command_count;
    let src = (flat / params.run_count) * params.command_count + run.x;
    var total = 0u;
    for (var offset = 0u; offset < run.y; offset += 64u) {
        let member = offset + lane;
        let source_word = (src + member) * 5u;
        let alive = member < run.y && commands[source_word + 1u] != 0u;
        let prefix = inclusive_scan(lane, vec2u(u32(alive), 0u));
        if alive {
            let dst = (n + src + total + prefix.x - 1u) * 5u;
            for (var i = 0u; i < 5u; i++) { commands[dst + i] = commands[source_word + i]; }
        }
        total += scan[63u].x;
        workgroupBarrier();
    }
    if lane == 0u { commands[(2u * n + flat) * 5u] = total; }
}
