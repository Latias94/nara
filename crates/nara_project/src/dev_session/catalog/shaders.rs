use serde_json::{Value, json};

pub(super) const DISSOLVE: &str = r"fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {
    let mask = fract(sin(dot(floor(uv * 48.0), vec2f(12.9898, 78.233))) * 43758.5453);
    let color = sampled * tint;
    return vec4f(color.rgb, color.a * step(material_parameters.progress, mask));
}";

pub(super) const MATERIAL: &str = r#"Material2d(
    shader: "0193a100-1111-7000-8000-000000000005",
    alpha_mode: Blend(Straight),
    parameters: {"progress": F32(0.45)},
    textures: {},
)"#;

pub(super) const BEACON: &str = r"struct MaterialParameters { glow: f32 }
@group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;

fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    let phase = input.time_seconds * 2.0 + input.instance_custom.x;
    let offset = input.world_normal * (0.04 * sin(phase));
    return VertexDisplacement(offset, input.world_normal, input.world_tangent);
}

fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    return SurfaceOverrideOutput(input.base_color, input.world_normal, input.metallic,
        0.4, input.ao, input.emissive, input.alpha_cutoff);
}

fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return input.shaded_color + vec3f(0.05, 0.25, 0.7) * material_parameters.glow;
}";

pub(super) const BEACON_META: &str = r#"AssetMeta(
    id: "0193a100-1111-7000-8000-000000000006",
    importer: "nara.shader-3d",
    settings: (tier: LeanPbr, vertex_bounds_padding: 0.05),
)"#;

pub(super) const POST: &str = r"@group(0) @binding(0) var scene: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
@group(0) @binding(3) var depth: texture_depth_2d;
@group(0) @binding(4) var normals: texture_2d<f32>;
@fragment fn fs_main(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(pos.xy);
    let color = textureLoad(scene, pixel, 0);
    if textureLoad(depth, pixel, 0) == 0.0 { return color; }
    let normal = textureLoad(normals, pixel, 0);
    let rim = (1.0 - abs(normal.z)) * normal.a;
    return vec4f(color.rgb + vec3f(0.0, 0.1, 0.2) * rim * color.a, color.a);
}";

const QUAD: &str = r"@vertex fn vs_main(@builtin(vertex_index) vertex: u32, @builtin(instance_index) instance: u32) -> FretVertex {
    return fret_quad_vertex(vertex, instance, 0.0);
}
@fragment fn fs_main(input: FretVertex) -> @location(0) vec4f {
    let item = fret_instances[input.instance];
    return fret_target_color(vec4f(0.1, 0.4, 0.8, 1.0) * fret_clip_coverage(input, item.clip));
}";

pub(super) fn items() -> Vec<Value> {
    vec![
        json!({"role":"2d","suffixes":[".2d.wesl",".2d.wgsl"],"scaffold":DISSOLVE,
            "filename":"dissolve.2d.wesl","material":MATERIAL,"material_suffix":".mat2d.ron",
            "hook":"material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f",
            "group":1,"bindings":{"0":"optional generated material_parameters uniform","1..8":"texture globals"},
            "stock":{"0":["sprite_texture","sprite_sampler"],"2":["nara_view"]},
            "max_fields":32,"max_uniform_bytes":65536,"max_textures":8,"field_types":["F32","I32","U32","Vec2","Vec3","Vec4","Color"],
            "layout":"Cook sorts names lexically. Set the shader sidecar ID to the material's shader UUID. Empty parameters omit binding 0."}),
        json!({"role":"3d","suffixes":[".3d.wesl",".3d.wgsl"],"scaffold":BEACON,
            "filename":"beacon.3d.wesl","meta":BEACON_META,
            "hooks":["vertex_displace","surface_override","lighting_custom"],
            "group":3,"bindings":{"0":"uniform struct (64 KiB maximum)","1":"read-only storage array (128 MiB maximum)","2..3":"reserved scene_color_image and scene_color_sampler","4..999":"float 2D textures, 2D arrays and non-comparison samplers"},
            "layout":"Cook reflects declared uniforms. Pass None to compile_material_3d_wesl for the same source. Only pass Some(layout) to inject an undeclared uniform inline. Set vertex_bounds_padding in meters for displacement.",
            "settings":["features","tier","vertex_bounds_padding","uses_scene_color"],
            "webgpu_per_stage":{"sampled_textures":16,"samplers":16,"storage_buffers":8,"storage_textures":4,"uniform_buffers":12},
            "tiers":{
                "FullPbr":{"group3_textures":2,"group3_samplers":7,"material_maps":10,"detail":"DetailLayer3d requires FullPbr. Scalar layers share an array. Stock maps are already budgeted."},
                "LeanPbr":{"group3_textures":6,"group3_samplers":9,"material_maps":5,"with_cloud_shadow_textures":5,"cloud":"The sixth slot suppresses automatic cloud shadow. Explicit cloud use with six textures fails."},
                "UnlitCustom":{"group3_textures":15,"group3_samplers":15,"material_maps":1,"lighting":"Base color map and emissive factor"}},
            "scene_color":"uses_scene_color consumes one group 3 texture and one sampler from the tier limits, including FullPbr transmission.",
            "wind":{"resources":["world_wind_noise","world_wind_sampler"],"cook_group":1,"cook_bindings":[5,6],"view_group":0,"view_bindings":[23,24],"budget":"Vertex-only. One texture and one sampler, independent of fragment allowances."},
            "cloud_shadow":"Lit view group 0 binding 17"}),
        json!({"role":"shader-graph","suffixes":[".shadergraph.ron"],"filename":"wind.shadergraph.ron","importer":"nara.shader-graph","product":"NM3S v1",
          "scaffold":r#"(schema:1,domain:Surface3d,tier:FullPbr,vertex_bounds_padding:0.1,nodes:{1:ConstVec3((0.0,0.1,0.0)),2:Time,3:Sin((node:2)),4:Mul((node:1),(node:3)),5:VertexDisplaceOutput(world_offset:(node:4))})"#,
          "parameters":"Name each parameter and supply a stable slot 0..31 and a Float, Vec2, Vec3 or Vec4 default. The name is the field ID and p{slot} is the reflected field.",
          "textures":"Slots 0 and 1 use G3:4 and G3:5 with shared sampler G3:6.","motion":"Displacement cannot depend on UniformParam.","subgraphs":"Relative paths share stable node IDs."}),
        json!({"role":"vfx-graph","suffixes":[".vfxgraph.ron"],"filename":"sparks.vfxgraph.ron","importer":"nara.vfx-graph","product":"NVFX v1",
          "scaffold":r#"(schema:1,simulation:GpuVisual,emitters:{"sparks":(spawn:(capacity:256,rate:12.0),initialize:(),update:(),events:[],outputs:(renderer:Billboard))})"#,
          "budget":{"max_particles":131072,"events_per_tick":4096,"max_event_depth":4,"max_sub_emitter_rules":16}}),
        json!({"role":"post","suffixes":[".post.wesl",".post.wgsl"],"scaffold":POST,"filename":"rim.post.wesl",
            "entry":"fs_main","group":0,"bindings":{"0":"linear premultiplied scene color","1":"sampler","2":"optional typed uniform","3":"reverse-Z depth, background zero","4":"view-space normals with coverage in alpha","5":"velocity in viewport UV","6":"PostProcessView uniform"},
            "wesl":"import nara::post::{PostProcessView, post_pixel, post_viewport_uv};",
            "PostProcessView":["inv_view_proj: mat4x4f","projection_params: vec4f","camera_position: vec3f","time_seconds: f32","sun_direction: vec3f","viewport_rect: vec4u"],
            "camera":"2D rejects bindings 3..5. This depth and normal scaffold requires 3D."}),
        json!({"role":"ui","suffixes":[".ui.wesl",".ui.wgsl"],"scaffold":QUAD,"filename":"panel.ui.wesl",
            "entries":["vs_main","fs_main"],"prelude":"QUAD_SHADER_PRELUDE","group":0,
            "bindings":{"0":"fret_globals","1":"fret_instances","2":"fret_clips"},
            "layout":"Cook prepends the quad prelude. Do not redeclare its globals or add bindings."}),
    ]
}
