use super::*;
use nara_asset::{BlendMode, TextureRef, allocate_anonymous_handle};
use nara_render_2d::{
    DirectionalLight2d,
    gpu::{MaterialDrawDiagnostics2d, MaterialDrawStage2d, MeshMaterialFailure2d},
    material::{
        Material2dDeclaration, Material2dGeneration, MaterialParameters,
        MaterialTextureDeclaration, Vec4,
    },
    mesh2d::{Mesh2dMaterialExtension, ShaderMaterial2d, WebGpuFallbackPolicy},
};

#[derive(MaterialParameters)]
#[material(crate = nara_render_2d::material)]
struct Parameters {
    #[material(id = "offset")]
    offset: Vec4,
}

fn material(
    image: Handle<ImageAsset>,
    alpha: AlphaMode,
    policy: WebGpuFallbackPolicy,
    displaced: bool,
) -> ShaderMaterial2d {
    let mut fields = Vec::new();
    let mut bindings = std::collections::BTreeMap::new();
    let mut samples = Vec::new();
    for slot in (1..=8).rev() {
        let id = format!("map-{slot}");
        let name = format!("map_{slot}");
        samples.push(format!("textureSample({name}, sprite_sampler, uv)"));
        fields.push(MaterialTextureDeclaration::new(&id, name, slot).unwrap());
        bindings.insert(id, TextureRef::handle(image));
    }
    let declaration = Material2dDeclaration::from_parameters::<Parameters>(
        "test.mesh-composition",
        1,
        alpha,
        fields,
    )
    .unwrap();
    let source = format!(
        r"
        fn mesh_vertex_displace(position: vec2f, uv: vec2f) -> vec2f {{
            let mask = textureSampleLevel(map_8, sprite_sampler, uv, 0.0).g;
            return material_parameters.offset.xy * mask * step(1.0, nara_view.viewport.z);
        }}
        fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {{
            return sampled * tint * ({}) * 0.125 * step(1.0, nara_view.viewport.z);
        }}
    ",
        samples.join(" + ")
    );
    let binding = Material2dGeneration::from_shader_source(declaration, &source)
        .unwrap()
        .bind(
            &Parameters {
                offset: Vec4::new(1.5, 0.0, 0.0, 0.0),
            },
            bindings,
        )
        .unwrap();
    let extension = if displaced {
        Mesh2dMaterialExtension::VertexDisplacement {
            max_offset: Vec2::X * 1.5,
        }
    } else {
        Mesh2dMaterialExtension::Fragment
    };
    binding
        .with_webgpu_fallback(policy)
        .with_mesh_extension(extension)
        .unwrap()
}

fn triangle(
    world: &mut World,
    skinned: bool,
    normal: Handle<ImageAsset>,
    position: Vec2,
    alpha: AlphaMode,
) -> Entity {
    let vertices = [
        Vec2::new(-0.55, -0.55),
        Vec2::new(0.55, -0.55),
        Vec2::new(0.0, 0.65),
    ]
    .map(|position| Mesh2dVertex {
        position,
        uv: position + Vec2::splat(0.5),
        color: [1.0; 4],
    })
    .to_vec();
    let geometry = if skinned {
        Mesh2dAsset::new_skinned(vertices, vec![0, 1, 2], vec![SkinWeight2d::rigid(0); 3])
    } else {
        Mesh2dAsset::new(vertices, vec![0, 1, 2])
    }
    .unwrap();
    let mesh = add_asset(world, geometry).unwrap();
    let host = world
        .spawn((
            Mesh2d::new(mesh).with_alpha_mode(alpha),
            Transform::from_translation(position.extend(0.0)),
        ))
        .id();
    if skinned {
        let joint = world
            .spawn((
                Bone2d::default(),
                Transform::from_rotation_z(FRAC_PI_2),
                ChildOf(host),
            ))
            .id();
        world.entity_mut(host).insert((
            Skeleton2d {
                joints: vec![joint.into()],
            },
            MeshSkin2d {
                normal_map: Some(normal.into()),
                ..Default::default()
            },
        ));
    }
    host
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn static_and_skinned_stock_fragment_and_displaced_alpha_matrix() {
    let (mut app, target) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn((
        camera(target, Color::BLACK),
        Lighting2d {
            ambient: Color::BLACK,
        },
    ));
    world.spawn(DirectionalLight2d::default().with_elevation(FRAC_PI_2));
    let normal = texture(world, &[[128, 128, 255, 255]]);
    let green = texture(world, &[[0, 255, 0, 255]]);
    let mut probes = Vec::new();
    for (column, alpha) in [
        AlphaMode::Opaque,
        AlphaMode::Mask { cutoff: 0.5 },
        AlphaMode::Blend(BlendMode::Straight),
        AlphaMode::Blend(BlendMode::Premultiplied),
        AlphaMode::Blend(BlendMode::Additive),
    ]
    .into_iter()
    .enumerate()
    {
        let fragment = material(green, alpha, WebGpuFallbackPolicy::Require, false);
        let displaced = material(green, alpha, WebGpuFallbackPolicy::Require, true);
        for (row, extension) in [None, Some(&fragment), Some(&displaced)]
            .into_iter()
            .enumerate()
        {
            for skinned in [false, true] {
                let position = Vec2::new(
                    column as f32 * 4.5 - 10.0,
                    6.0 - row as f32 * 5.0 - if skinned { 2.0 } else { 0.0 },
                );
                let host = triangle(
                    world,
                    skinned,
                    normal,
                    position,
                    if extension.is_some() {
                        AlphaMode::Opaque
                    } else {
                        alpha
                    },
                );
                if let Some(extension) = extension {
                    world.entity_mut(host).insert(extension.clone());
                }
                probes.push((position, row));
            }
        }
    }
    let mut runner = runner(app, target);
    let output = runner.step(STEP).unwrap();
    capture(&runner, &output, "mesh-alpha.png");
    let pixels = runner.readback_primary(&output).unwrap();
    for (position, row) in probes {
        // A pre-skin offset would rotate onto +Y, leaving the +X probe black.
        let sample = if row == 2 {
            assert_eq!(at(&pixels, position), BLACK);
            position + Vec2::X * 1.5
        } else {
            position
        };
        let [r, g, b, _] = at(&pixels, sample);
        assert!(g > 220, "{sample:?} rgb={r},{g},{b}");
        assert_eq!(r > 220 && b > 220, row == 0, "{sample:?}");
    }
    assert!(
        runner
            .runtime()
            .world()
            .resource::<MaterialDrawDiagnostics2d>()
            .take()
            .is_empty()
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn missing_mesh_texture_reports_stock_and_require_then_recovers() {
    let (mut app, target) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(target, Color::BLACK));
    let normal = texture(world, &[[128, 128, 255, 255]]);
    let host = triangle(world, true, normal, Vec2::ZERO, AlphaMode::Opaque);
    let missing = allocate_anonymous_handle().unwrap();
    world.entity_mut(host).insert(material(
        missing,
        AlphaMode::Opaque,
        WebGpuFallbackPolicy::Stock,
        true,
    ));
    let mut runner = runner(app, target);
    let diagnostics = runner
        .runtime()
        .world()
        .resource::<MaterialDrawDiagnostics2d>()
        .clone();
    let output = runner.step(STEP).unwrap();
    assert!(at(&runner.readback_primary(&output).unwrap(), Vec2::ZERO)[0] > 220);
    drop(output);
    let expect_failure = |policy| {
        let entries = diagnostics.take();
        assert!(
            entries.iter().any(|d| d.stage
                == MaterialDrawStage2d::Mesh {
                    entity: host,
                    policy,
                    reason: MeshMaterialFailure2d::MissingTexture,
                }),
            "{entries:?}"
        );
    };
    expect_failure(WebGpuFallbackPolicy::Stock);
    edit(&mut runner, |world| {
        world.entity_mut(host).insert(material(
            missing,
            AlphaMode::Opaque,
            WebGpuFallbackPolicy::Require,
            true,
        ));
    });
    let Err(OffscreenRunnerError::Gpu(WgpuRenderError::Validation(message))) = runner.step(STEP)
    else {
        panic!("required material must fail validation");
    };
    assert!(message.contains("MissingTexture"));
    expect_failure(WebGpuFallbackPolicy::Require);
    edit(&mut runner, |world| {
        let green = texture(world, &[[0, 255, 0, 255]]);
        world.entity_mut(host).insert(material(
            green,
            AlphaMode::Opaque,
            WebGpuFallbackPolicy::Require,
            true,
        ));
    });
    let output = runner.step(STEP).unwrap();
    assert!(at(&runner.readback_primary(&output).unwrap(), Vec2::X * 1.5)[1] > 220);
    assert!(diagnostics.take().is_empty());
}

fn replace_mask(
    base: &ShaderMaterial2d,
    mask: impl Into<TextureRef>,
    policy: WebGpuFallbackPolicy,
) -> ShaderMaterial2d {
    let binding = base.clone().with_texture("map-8", mask).unwrap();
    binding
        .with_webgpu_fallback(policy)
        .with_mesh_extension(base.extension())
        .unwrap()
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn extra_mesh_target_uses_current_producers_and_reports_missing_bindings() {
    use WebGpuFallbackPolicy::{Require, Stock};
    use nara_render_core::RenderFramePacketError;
    let (mut app, target) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(target, Color::BLACK));
    let extra = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), target.extent())
        .unwrap()
        .with_post_process_mode(PostProcessMode::Disabled);
    // A registered but retained target without a camera has no packet this frame.
    let mut targets = world.resource_mut::<RenderImageTargets>();
    targets.insert(target);
    targets.insert(extra);
    targets.retain_target(extra.image());
    let green = texture(world, &[[0, 255, 0, 255]]);
    let host = triangle(world, true, green, Vec2::ZERO, AlphaMode::Opaque);
    let base = material(green, AlphaMode::Opaque, Stock, true);
    world
        .entity_mut(host)
        .insert(replace_mask(&base, extra.image(), Stock));
    let mut runner = runner(app, target);
    let diagnostics = runner
        .runtime()
        .world()
        .resource::<MaterialDrawDiagnostics2d>()
        .clone();
    let check = |policy| {
        let entries = diagnostics.take();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].stage,
            MaterialDrawStage2d::Mesh {
                entity: host,
                policy,
                reason: MeshMaterialFailure2d::TextureBinding(8),
            }
        );
        assert!(matches!(
            entries[0].error,
            WgpuRenderError::InvalidTarget(_)
        ));
    };
    let output = runner.step(STEP).unwrap();
    assert_eq!(
        at(&runner.readback_primary(&output).unwrap(), Vec2::ZERO),
        [255; 4]
    );
    drop(output);
    check(Stock);
    edit(&mut runner, |world| {
        world
            .entity_mut(host)
            .insert(replace_mask(&base, extra.image(), Require));
    });
    assert!(
        matches!(runner.step(STEP), Err(OffscreenRunnerError::Gpu(WgpuRenderError::Validation(message)))
        if message.contains("TextureBinding(8)"))
    );
    check(Require);
    edit(&mut runner, |world| {
        world.spawn(camera(extra, Color::GREEN).with_render_layers(RenderLayers::NONE));
    });
    let output = runner.step(STEP).unwrap();
    let pixels = runner.readback_primary(&output).unwrap();
    assert_eq!(at(&pixels, Vec2::ZERO), BLACK);
    assert!(at(&pixels, Vec2::X * 1.5)[1] > 220);
    assert!(diagnostics.take().is_empty());
    drop(output);
    edit(&mut runner, |world| {
        world
            .entity_mut(host)
            .insert(replace_mask(&base, target.image(), Stock));
    });
    assert!(matches!(
        runner.step(STEP),
        Err(OffscreenRunnerError::Gpu(WgpuRenderError::Frame(
            RenderFramePacketError::TargetCycle { .. }
        )))
    ));
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mesh_texture_capacity_reports_again_after_successful_rebind() {
    let (mut app, target) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(target, Color::BLACK));
    let green = texture(world, &[[0, 255, 0, 255]]);
    let host = triangle(world, false, green, Vec2::ZERO, AlphaMode::Opaque);
    let policy = WebGpuFallbackPolicy::Stock;
    let base = material(green, AlphaMode::Opaque, policy, true);
    let mut runner = runner(app, target);
    let width = runner
        .renderer_mut()
        .context()
        .device()
        .limits()
        .max_texture_dimension_2d
        + 1;
    let diagnostics = runner
        .runtime()
        .world()
        .resource::<MaterialDrawDiagnostics2d>()
        .clone();
    let oversized = ImageAsset::new(
        ImageExtent::new(width, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![255; width as usize * 4],
    )
    .unwrap();
    let invalid = replace_mask(&base, TextureRef::inline(oversized), policy);
    for (candidate, expected) in [(&invalid, 1), (&invalid, 0), (&base, 0), (&invalid, 1)] {
        edit(&mut runner, |world| {
            world.entity_mut(host).insert(candidate.clone());
        });
        let output = runner.step(STEP).unwrap();
        let pixels = runner.readback_primary(&output).unwrap();
        assert_eq!(at(&pixels, Vec2::ZERO) == BLACK, candidate == &base);
        let failures = diagnostics.take();
        assert_eq!(failures.len(), expected);
        for failure in failures {
            assert!(matches!(failure.error, WgpuRenderError::Capacity(_)));
            assert_eq!(
                failure.stage,
                MaterialDrawStage2d::Mesh {
                    entity: host,
                    policy,
                    reason: MeshMaterialFailure2d::TextureBinding(8),
                }
            );
        }
    }
}
