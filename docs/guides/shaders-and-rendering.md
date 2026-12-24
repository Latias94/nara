# Shaders and rendering

Use `dev-3d` for source shaders and Cook for shipping WGSL. If a tool compiles WESL itself,
enable `shader-wesl` alongside its renderer profile. The [3D starter](first-3d-game.md)
covers profile selection and the local `winit` patch.

## Choosing a material

Use `SpriteMaterial` for built-in texture, sampling, alpha and tint. Attach `ShaderMaterial2d`
to a sprite, tile map or mesh for a custom fragment hook. Mesh displacement needs explicit
finite bounds through `with_vertex_displacement`. A `LightSurface2d` normal map takes priority
over the sprite map, even while loading. Check `Sprite::normal_map_shadowed` to detect both.

A `.mat2d.ron` file references a `.2d.wesl` or `.2d.wgsl` hook and image UUIDs.

```ron
Material2d(
    shader: "0193a100-1111-7000-8000-000000000005",
    alpha_mode: Blend(Straight),
    parameters: {"progress": F32(0.45), "edge_color": Color((1.0, 0.4, 0.0, 1.0))},
    textures: {"noise": "0193a100-1111-7000-8000-000000000003"},
)
```

Cook orders names lexically. The optional uniform at group 1 binding 0 holds up to 32 fields
(`F32`, `I32`, `U32`, `Vec2`, `Vec3`, `Vec4` or linear RGBA `Color`). Omitting parameters
emits no uniform. Up to eight texture globals occupy bindings 1 through 8. Straight alpha is
the default. Other choices are `Opaque`, `Blend(Premultiplied)` and `Additive`. Each material
carries its own proof for the flat, normal and forward programs, so multiple layouts can share
one lowered hook. Recook after changing the hook, declaration or stock shaders.

For 3D surfaces use `StandardMaterial`. Resolve product and handle slots with `into_inline_clone`
before local edits. Attach `DetailLayer3d` for procedural microstructure, triplanar projection
and image detail. Use `ShaderMaterial3d` for custom hooks. Both physics plugins use the same
`PhysicsMaterial` for collider friction and restitution.

## Material hooks

Save this as `beacon.3d.wesl`. Nara provides the hook input and output structs. Declare the
uniform in the file so Cook and inline compilation can reflect the same layout. Omit any
hook that should keep its stock behavior.

```wesl
struct MaterialParameters { glow: f32 }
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
}
```

`vertex_displace` returns a world-axis offset and runs for coverage passes such as shadows.
Set a conservative `vertex_bounds_padding` in meters. `surface_override` changes the surface
inputs to shading. `lighting_custom` changes the shaded RGB. Use `FullPbr` for all stock maps,
`LeanPbr` for the common five maps, or `UnlitCustom` for base color and emissive.

Save the matching `beacon.3d.wesl.meta` beside the shader. Use a unique, stable asset ID.

```ron
AssetMeta(
    id: "0193a100-1111-7000-8000-000000000006",
    importer: "nara.shader-3d",
    settings: (tier: LeanPbr, vertex_bounds_padding: 0.05),
)
```

Cook accepts `features`, `tier`, `vertex_bounds_padding` and `uses_scene_color` in settings.
It passes `None` for the parameter layout. Use `None` inline too. Passing `Some(layout)` would
generate a second uniform. The Rust derive below packs values for the reflected fields.

`compile_material_3d_wesl` is a development and authoring API. Enable `shader-authoring` or
`dev-3d` when compiling source WESL in a 3D build. Pass the file contents to `beacon` during
setup, for example with `include_str!("beacon.3d.wesl")`. Shipping builds use `AssetServer` to
load the cooked material shader product.

```rust
use nara::prelude::*;
use nara::{pbr_shader::compile_material_3d_wesl, render_core::shader::WeslSource};

#[derive(MaterialParameters)]
struct BeaconParams {
    glow: f32,
}

fn beacon(world: &mut World, source: &str) -> Result<Entity, Box<dyn std::error::Error>> {
    let shader = compile_material_3d_wesl(
        WeslSource::new("beacon.3d.wesl", source),
        None,
        Material3dOptions {
            tier: MaterialLayoutTier::LeanPbr,
            vertex_bounds_padding: 0.05,
            ..Default::default()
        },
        |path, _| Err(format!("unexpected project import {path}")),
    )?;
    let shader = Shader3dAsset::from_compiled(shader);
    let material = ShaderMaterial3d::from_cooked_parameters(&shader, &BeaconParams { glow: 0.8 })?;
    Ok(world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE)?),
        StandardMaterial::default(), material,
        MaterialInstanceData3d(Vec4::new(1.5, 0.0, 0.0, 0.0)),
    )).id())
}
```

## Post-processing

Insert the component for each effect on its camera. `HdrSettings` selects tone mapping (3D cameras
default to AgX). Use `TaaSettings` for temporal antialiasing, `SsrSettings` for screen-space
reflections, `DepthOfFieldSettings` (optionally driven by `CameraLens` / `LensTrack`),
`MotionBlurSettings`, `BloomSettings::hdr()` / `BloomSettings::soft_2d()`,
`VignetteSettings`, `ScreenFadeSettings`, and `SharpenSettings::mild()` / `strong()`.
`FxaaSettings` and dual-LUT `ColorGradingSettings` add antialiasing and seasonal/mood color
grading. For stylized rendering, attach `PainterlySettings3d` (multi-pass anisotropic Kuwahara),
`InkCreaseSettings3d` (sky-excluded depth/normal creases), or `OutlineSettings3d` with
`Outline3d::with_color`. Every camera effect defaults to `enabled: true` when attached and runs
when enabled with active settings.

Save this custom effect as `scan.post.wesl`. Declare just the scene inputs it needs. Binding 3
is reverse-Z depth with zero for background. Binding 4 holds view-space normals with coverage
in alpha. Binding 5 holds current minus previous viewport UV in XY and automatically requests
motion vectors. Binding 6 supplies `PostProcessView` on 2D and 3D cameras. Its `time_seconds`
follows virtual time, `viewport_rect` uses physical pixels, and `inv_view_proj` maps clip XY to
world XY on a 2D view. The renderer reports an error when a 2D effect requests bindings 3–5.

```wesl
import nara::post::{PostProcessView, post_pixel, post_viewport_uv};

@group(0) @binding(0) var scene: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
@group(0) @binding(3) var depth: texture_depth_2d;
@group(0) @binding(4) var normals: texture_2d<f32>;
@group(0) @binding(5) var velocity: texture_2d<f32>;
@group(0) @binding(6) var<uniform> view: PostProcessView;

@fragment fn fs_main(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = post_pixel(position);
    let color = textureLoad(scene, pixel, 0);
    if textureLoad(depth, pixel, 0) == 0.0 { return color; }
    let normal = textureLoad(normals, pixel, 0);
    let motion = length(textureLoad(velocity, pixel, 0).xy);
    let uv = post_viewport_uv(view, position);
    let scan = 0.5 + 0.5 * sin(uv.y * 120.0 - view.time_seconds * 5.0);
    return vec4f(color.rgb + vec3f(0.0, 0.15, 0.25) * color.a * normal.a *
        abs(normal.z) * scan * (0.2 + min(motion * 20.0, 0.8)), color.a);
}
```

Load or cook `scan.post.wesl` as a `PostProcessShaderAsset`. Insert `CustomPostProcess` on each
camera that should run it. `AfterView` uses that view's scene inputs before tone mapping. To
chain several effects, insert `CustomPostProcessStack(vec![...])`. The renderer follows stage
order and runs the entries in vector order within each stage. Keep scene color premultiplied and
linear. To create the asset from plain WGSL, use `PostProcessShaderAsset::from_wgsl`.

```rust
use nara::prelude::*;

fn install_scan(world: &mut World, camera: Entity, shader: Handle<PostProcessShaderAsset>) {
    world.entity_mut(camera).insert(CustomPostProcess::new(shader, PostProcessStage::AfterView));
}
```

Use `FullscreenMaterial` for an effect with typed per-camera parameters. Register the component
type once and insert an instance on each participating camera. Registration validates static
WGSL and checks the size of the Rust uniform against binding 2. Match the WGSL field order and
padding when using a Rust `#[repr(C)]` uniform with `nara::NoUninit` or `nara::Pod`. For a shader
with no parameter binding, use `()` as the uniform type. Override `enabled` to toggle an effect
from its camera component. Use `FullscreenShader::Asset` and implement `shader_asset` to use a
hot-reloadable shader.

```rust
use nara::prelude::*;
use nara::render_wgpu::wgpu;

#[derive(Component)]
struct Tint([f32; 4]);

impl FullscreenMaterial for Tint {
    const STAGE: PostProcessStage = PostProcessStage::AfterToneMapping;
    const SHADER: FullscreenShader = FullscreenShader::Wgsl(r"
            @group(0) @binding(0) var scene: texture_2d<f32>;
            @group(0) @binding(1) var linear_sampler: sampler;
            struct TintParams { color: vec4f }
            @group(0) @binding(2) var<uniform> tint: TintParams;

            @fragment fn fs_main(@builtin(position) p: vec4f) -> @location(0) vec4f {
                return textureLoad(scene, vec2i(p.xy), 0) * tint.color;
            }
        ");
    type Uniform = [f32; 4];

    fn uniform(&self) -> Self::Uniform {
        self.0
    }
}

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let mut app = App::new();
app.add_plugins(DefaultPlugins::offscreen())?;
app.register_fullscreen_material::<Tint>()?;
# if std::env::var("WGPU_BACKEND").as_deref() != Ok("vulkan") { return Ok(()); }
let gpu = OffscreenRunner::request_gpu(Some(wgpu::Backends::VULKAN), None)?;
let mut builder = OffscreenRunner::builder(gpu, app, Extent2d::new(8, 8).unwrap(), Default::default())?;
let image = builder.primary_image().image();
builder.app_mut().world_mut()?.spawn((
    Camera::pbr_3d().with_target(RenderTarget::Image(image)).with_clear_color(Color::WHITE),
    HdrSettings::linear(),
    Tint([0.0, 0.0, 1.0, 1.0]),
));
let mut runner = builder.start()?;
let frame = runner.step(std::time::Duration::ZERO)?;
assert_eq!(runner.readback_primary(&frame)?, [0, 0, 255, 255].repeat(64));
runner.finish()?;
# Ok(())
# }
```

## Render features and view passes

`Render3dPlugin` installs the stock 3D pipeline and its camera effects. Use `Render3dCorePlugin`
alone for the stock draws without camera effects. To install the camera effects for another
`Gpu3dPass`, call `post_process3d::register_camera_post_process` with its `ViewPipelineId` after
registering that pass. TAA and motion blur request velocity when their passes are active. An
explicit `MotionVectors3d` component controls velocity for independent consumers.

Extend a `Gpu3dPass` with `app.add_render_feature_3d` during setup. Its `FeatureDescriptor` declares the stage,
attachment flags, and which hook first writes or reads each shared texture. A producer supplies
the allocation through `texture_descriptor` and initializes it via `ViewBlackboard::write`.
Consumers use `read` for required inputs or `optional_read` when they can draw without the
producer. Both return typed errors for access outside the declared hook. A required input's
producer must be active and write before the read, including reads from features that only draw.
`board.attachments()` supplies view metadata and textures. In preparation, use `mesh_buffers` and
`sampled_image` to reuse renderer-owned resources. Use `residency_bind_groups` with the allocation
IDs returned by the renderer for shared bindings.

```rust
use nara::app::{App, PluginError};
use nara::render3d::{
    FeatureDescriptor, FeatureFlags, FeatureHook, FeatureTextureRead, RenderFeature3d,
    RenderFeature3dAppExt, RenderFeature3dStage, ViewBlackboard,
};
use nara::render_core::ViewPipelineId;
use nara::render_wgpu::{
    GraphResourceKey, WgpuRenderError, wgpu,
};

const LIGHT_MASK: GraphResourceKey = GraphResourceKey::new("game.lighting", "mask");

struct MaskConsumer;

impl RenderFeature3d for MaskConsumer {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::OPAQUE_DEPTH,
            shared_reads: &[FeatureTextureRead {
                key: LIGHT_MASK,
                hook: FeatureHook::Draw,
                optional: true,
            }],
            ..FeatureDescriptor::new(RenderFeature3dStage::BeforeTransparent)
        }
    }

    fn draw(
        &mut self,
        _: &mut wgpu::RenderPass<'_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let _mask = board.optional_read(LIGHT_MASK)?;
        let _depth = board.attachments().opaque_depth;
        // Bind the available textures and draw here.
        Ok(())
    }
}

fn install_feature(app: &mut App) -> Result<(), PluginError> {
    app.add_render_feature_3d(ViewPipelineId::RENDER_3D, MaskConsumer)?;
    Ok(())
}
```

Desktop and offscreen hosts adopt passes after `Startup`. With `gpu-timestamps`, use the ECS
resource `GpuProfilerConfig` to enable pass or scope profiling and reserve named GPU counter
ranges. In a feature's prepare hook, `record_scope` names nested work and `gpu_counter_buffer`
provides the shared shader counter buffer. Inspect `GpuTelemetry` for completed samples and
trace spans, and `RenderShaderErrors` for active pipeline and fullscreen shader errors.

Register a `RenderViewPass` under its own `ViewPipelineId` to own a view pipeline. Insert the ID
on the camera to select that pipeline. `extract` captures ECS data from the target packet before
planning. A submission can plan several targets before recording, so this probe keeps its counts
by `RenderViewId`. `plan` declares each `ViewStepId` and names its resource versions.
`record` receives those versions as `ViewPassResources`. This probe clears the whole attachment
and is intended for a single full-target view.

```rust
use std::collections::HashMap;
use nara::prelude::*;
use nara::render_core::{ExtractedView, RenderFramePacket, RenderViewId, ViewPipelineId, graph::PassId};
use nara::render_wgpu::{
    GraphResourceKey, RenderPassContext, RenderPassRegistry, RenderViewPass, ViewGraph,
    ViewPassResources, ViewStepId, WgpuRenderError, begin_color_pass, wgpu,
};

const PROBE: ViewPipelineId = ViewPipelineId::new("game.clear_probe");
const CLEAR: ViewStepId = ViewStepId::new("clear");

struct ClearProbe {
    meshes: QueryState<&'static Mesh3d>,
    counts: HashMap<RenderViewId, usize>,
}

impl RenderViewPass for ClearProbe {
    fn begin_frame_extraction(&mut self, _: &World, _: &[&RenderFramePacket], _: bool) {
        self.counts.clear();
    }

    fn extract(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        _has_consumer: &dyn Fn(RenderViewId, &'static str) -> bool,
    ) {
        self.meshes.update_archetypes(world);
        let count = self.meshes.iter_manual(world).count();
        self.counts.extend(frame.views().iter().map(|view| (view.id, count)));
    }

    fn plan(&self, graph: &mut ViewGraph<'_>, _: &ExtractedView) -> Result<(), WgpuRenderError> {
        let color = graph.next_version(graph.scene_color());
        graph.add_pass(PassId("game.clear_probe"), CLEAR, &[], &[color]);
        graph.set_scene_color(color);
        Ok(())
    }

    fn record(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: ViewStepId,
        resources: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        assert_eq!(step, CLEAR);
        let target = resources.write(GraphResourceKey::SCENE_COLOR)?.target;
        let count = self.counts[&view.id];
        let color = wgpu::Color { r: 0.0, g: 0.02 * count.min(20) as f64, b: 0.1, a: 1.0 };
        let _pass = begin_color_pass(ctx.encoder, target.view, "clear probe", wgpu::LoadOp::Clear(color));
        Ok(())
    }
}

fn install_probe(
    passes: &mut RenderPassRegistry,
    world: &mut World,
    camera: Entity,
) -> Result<(), WgpuRenderError> {
    let meshes = world.query::<&Mesh3d>();
    passes.register_view_pass(PROBE, ClearProbe { meshes, counts: HashMap::new() })?;
    world.entity_mut(camera).insert(PROBE);
    Ok(())
}
```

## Compute graph

Each dispatch captures its buffers. Swap the read and write roles between dispatches, and
keep the two storage bindings disjoint. This native example submits three updates on one device.

```rust
use nara::render_wgpu::{ComputeBindGroup, ComputeBinding, ComputePassSpec, ComputePingPongBuffer,
    ComputePipelineSpec, GpuComputeGraph, GpuContext, WgpuRenderError, wgpu};

fn step(gpu: &GpuContext) -> Result<ComputePingPongBuffer, WgpuRenderError> {
    let shader = ComputePipelineSpec { label: "increment", entry_point: "main", source: r"
        @group(0) @binding(0) var<storage, read> src: array<u32>;
        @group(0) @binding(1) var<storage, read_write> dst: array<u32>;
        @compute @workgroup_size(1) fn main(@builtin(global_invocation_id) id: vec3u) {
            dst[id.x] = src[id.x] + 1u;
        }
    " }.compile(gpu)?;
    let usage = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC;
    let mut buffers = ComputePingPongBuffer::new(gpu, "values", 16, usage)?;
    buffers.current().write_pod(gpu, 0, &[1_u32, 2, 3, 4])?;
    let mut graph = GpuComputeGraph::new();
    for _ in 0..3 {
        graph.add_pass(gpu, ComputePassSpec { label: "step", pipeline: &shader,
            workgroups: [4, 1, 1], bind_groups: &[ComputeBindGroup { group: 0, bindings: &[
                ComputeBinding::StorageBuffer { binding: 0, buffer: buffers.current(), read_only: true },
                ComputeBinding::StorageBuffer { binding: 1, buffer: buffers.next(), read_only: false },
            ] }],
        })?;
        buffers.swap();
    }
    graph.submit(gpu)?;
    Ok(buffers)
}
```

The final values in `buffers.current()` are `[4, 5, 6, 7]`. Poll the submission or use
`readback_compute_buffer` before reading on the CPU. Use `add_pass_async` and
`readback_compute_buffer_async` on browser Wasm.
