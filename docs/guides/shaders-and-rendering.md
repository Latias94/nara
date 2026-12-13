# Shaders and rendering

Use `dev-3d` for source shaders and Cook for shipping WGSL. If a tool compiles WESL itself,
enable `shader-wesl` alongside its renderer profile. The [3D starter](first-3d-game.md)
covers profile selection and the local `winit` patch.

## Material hooks

Save this as `beacon.3d.wesl`. Nara provides the hook structs
and the `material_parameters` binding. Omit any hook that should keep its stock behavior.

```wesl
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

Pass the file contents to `beacon` during setup, for example with `include_str!("beacon.3d.wesl")`.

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
        Some(&BeaconParams::parameter_layout()?),
        Material3dOptions {
            tier: MaterialLayoutTier::LeanPbr,
            vertex_bounds_padding: 0.05,
            ..Default::default()
        },
        |path, _| Err(format!("unexpected project import {path}")),
    )?;
    let shader = Material3dShaderAsset::from_compiled(shader);
    let material = Material3d::from_cooked_parameters(&shader, &BeaconParams { glow: 0.8 })?;
    Ok(world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE)?),
        StandardMaterial::default(), material,
        MaterialInstanceData3d(Vec4::new(1.5, 0.0, 0.0, 0.0)),
    )).id())
}
```

## Post-processing

Insert `FxaaSettings` and `ColorGradingSettings` on a camera to enable the stock passes.
`HdrSettings` selects tone mapping. A 3D camera without it uses AgX.
`PostProcessSettings` holds bloom, vignette, and fade. Choose `BloomSettings.mode` for the
bloom algorithm and `VignetteSettings.roundness` for the shape. Use `OutlineSettings3d` for
outline color and width and `Outline3d::with_color` for individual objects.

Save this custom effect as `scan.post.wesl`. Declare just the scene inputs it needs. Binding 3
is reverse-Z depth with zero for background. Binding 4 holds view-space normals with coverage
in alpha. Binding 5 holds current minus previous viewport UV in XY and requires
`MotionVectors3d` on the camera. Binding 6 uses the embedded view uniform.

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
camera that should run it. `AfterView` uses that view's scene inputs before tone mapping. The
shader interface scopes this effect to 3D and binds the declared inputs. A view skips the effect
when a requested attachment is absent. Keep scene color premultiplied and linear. To create the
asset from plain WGSL, use `PostProcessShaderAsset::from_wgsl`.

```rust
use nara::prelude::*;
use nara::render_core::shader::PostProcessShaderAsset;
use nara::render_wgpu::{CustomPostProcess, PostProcessStage};

fn install_scan(world: &mut World, camera: Entity, shader: Handle<PostProcessShaderAsset>) {
    world.entity_mut(camera).insert((
        MotionVectors3d::default(),
        CustomPostProcess::new(shader, PostProcessStage::AfterView),
    ));
}
```

Use `FullscreenMaterial` for an effect with typed per-camera parameters. Register the component
type once and insert an instance on each participating camera. The uniform layout must match
binding 2. For a shader with no parameter binding, use `()` as the uniform type.

```rust
use nara::prelude::*;
use nara::render_wgpu::{FullscreenMaterial, FullscreenMaterialAppExt, FullscreenShader, PostProcessStage};

#[derive(Component)]
struct Tint([f32; 4]);

impl FullscreenMaterial for Tint {
    const STAGE: PostProcessStage = PostProcessStage::AfterToneMapping;
    type Uniform = [f32; 4];

    fn shader(&self) -> FullscreenShader {
        FullscreenShader::Wgsl(r"
            @group(0) @binding(0) var scene: texture_2d<f32>;
            @group(0) @binding(1) var linear_sampler: sampler;
            @group(0) @binding(2) var<uniform> tint: vec4f;

            @fragment fn fs_main(@builtin(position) p: vec4f) -> @location(0) vec4f {
                return textureLoad(scene, vec2i(p.xy), 0) * tint;
            }
        ")
    }

    fn uniform(&self) -> Self::Uniform {
        self.0
    }
}

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let mut app = App::new();
app.register_fullscreen_material::<Tint>()?;
let mut camera = app.world_mut()?.spawn(Camera3d::default());
camera.insert(Tint([0.9, 0.95, 1.0, 1.0]));
# Ok(())
# }
```

## Render features and view passes

`Render3dPlugin` installs the stock 3D pipeline and its camera effects. Use `Render3dCorePlugin`
alone for the stock draws without camera effects. To install the camera effects for another
`Gpu3dPass`, call `post_process3d::register_camera_post_process` with its `ViewPipelineId` after
registering that pass. TAA and motion blur request velocity when their passes are active. An
explicit `MotionVectors3d` component controls velocity for independent consumers.

Extend a `Gpu3dPass` with `register_feature`. Its `FeatureDescriptor` declares the stage,
attachment flags, and which hook first writes or reads each shared texture. A producer supplies
the allocation through `texture_descriptor` and initializes it via `ViewBlackboard::write`.
Consumers use `read` for required inputs or `optional_read` when they can draw without the
producer. Both return typed errors for access outside the declared hook. A required input's
producer must be active and write before the read, including reads from features that only draw.

```rust
use nara::render3d::{
    FeatureDescriptor, FeatureFlags, FeatureHook, FeatureTextureRead, Gpu3dPass, RenderFeature3d,
    RenderFeature3dStage, ViewBlackboard,
};
use nara::render_core::ViewPipelineId;
use nara::render_wgpu::{
    GraphResourceKey, RenderPassRegistry, ViewFrameContext3d, WgpuRenderError, wgpu,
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
        _: &ViewFrameContext3d,
        _: &mut wgpu::RenderPass<'_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let _mask = board.optional_read(LIGHT_MASK)?;
        let _depth = board.attachments().opaque_depth;
        // Bind the available textures and draw here.
        Ok(())
    }
}

fn install_feature(passes: &mut RenderPassRegistry) -> Option<()> {
    let pass = passes.view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)?;
    pass.register_feature(MaskConsumer);
    Some(())
}
```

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
