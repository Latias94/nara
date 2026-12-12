# Shaders and rendering

Use `dev-3d` for source shaders and Cook for shipping WGSL. If a tool compiles WESL itself,
enable `shader-wesl` alongside its renderer profile. The [3D starter](first-3d-game.md)
covers profile selection and the local `winit` patch.

## Material hooks

Save this as `beacon.3d.wesl` next to the Rust module below. Nara provides the hook structs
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

```rust
use nara::prelude::*;
use nara::render_core::{material::compile_material_3d_wesl, shader::WeslSource};

#[derive(MaterialParameters)]
struct BeaconParams {
    glow: f32,
}

fn beacon(world: &mut World) -> Result<Entity, Box<dyn std::error::Error>> {
    let shader = compile_material_3d_wesl(
        WeslSource::new("beacon.3d.wesl", include_str!("beacon.3d.wesl")),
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

Insert `FxaaSettings` and `ColorGradingSettings` to enable the stock passes. `HdrSettings`
selects tone mapping and 3D defaults to AgX when the resource is absent.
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

Use the `AssetPlugin` world and register at `AfterView` for each view's own inputs. The shader
interface automatically scopes the pass to 3D and binds the declared textures. A view with
missing inputs skips the effect. Keep scene color premultiplied and linear. For plain WGSL,
use `CustomPostProcess::from_wgsl(world, "scan", source)`.

```rust
use nara::prelude::*;
use nara::render_core::{graph::PassId, shader::{PostProcessShaderAsset, WeslSource}};
use nara::render_wgpu::{PostProcessStage, RenderPassRegistry};

fn install_scan(world: &mut World, passes: &mut RenderPassRegistry)
    -> Result<(), Box<dyn std::error::Error>>
{
    let shader = PostProcessShaderAsset::from_wesl(WeslSource::new(
        "scan.post.wesl", include_str!("scan.post.wesl"),
    ))?;
    let effect = CustomPostProcess::from_shader(world, shader)?;
    passes.register_post_process(PassId("game.scan"), PostProcessStage::AfterView, effect)?;
    Ok(())
}
```

## Render features and view passes

Extend the stock renderer by calling `Gpu3dPass::register_feature(stage, feature)` on the pass
from `RenderPassRegistry::view_pass_mut::<Gpu3dPass>(ViewDimension::ThreeD)`. Implement
`RenderFeature3d::extract` to snapshot ECS data, `prepare` to stage GPU resources, and `record`
to issue draws. Select a stage such as `BeforeTransparent` and request opaque depth through
`needs_opaque_depth` when your feature needs it.

Replace the view pass when you own the whole view pipeline. This probe clears a single
full-target 3D view. Initialize its query with `world.query::<&Mesh3d>()` in setup, remove the
stock owner with `remove_view_pass`, and call `register_view_pass` for the same dimension.

```rust
use nara::prelude::*;
use nara::render_core::{ExtractedView, RenderFramePacket, ViewMapping, graph::PassId};
use nara::render_wgpu::{GraphPass, RenderPassContext, RenderViewPass, ViewGraph, WgpuRenderError, wgpu};

struct ClearProbe(QueryState<&'static Mesh3d>, usize);

impl RenderViewPass for ClearProbe {
    fn prepare(&mut self, world: &World, _: &RenderFramePacket) {
        self.0.update_archetypes(world);
        self.1 = self.0.iter_manual(world).count();
    }

    fn plan(&self, graph: &mut ViewGraph<'_>, _: &ExtractedView) -> Result<(), WgpuRenderError> {
        let color = graph.next_version(graph.scene_color());
        graph.add_pass(PassId("game.clear_probe"), 0, &[], &[color]);
        graph.set_scene_color(color);
        Ok(())
    }

    fn record(&mut self, ctx: &mut RenderPassContext<'_>, view: &ExtractedView,
        _: u8, _: GraphPass<'_>) -> Result<(), WgpuRenderError>
    {
        let ViewMapping::ThreeD(mapping3d) = view.mapping else { return Ok(()) };
        let eye = mapping3d.camera_world_position().unwrap_or(Vec3::ZERO);
        let color = wgpu::Color { r: f64::from(eye.y.abs().min(10.0)) * 0.1,
            g: 0.02 * self.1.min(20) as f64, b: 0.1, a: 1.0 };
        ctx.begin_color_pass("clear probe", wgpu::LoadOp::Clear(color));
        Ok(())
    }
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
