#[cfg(all(feature = "shader-reflect", not(target_family = "wasm")))]
use std::collections::BTreeMap;
use std::sync::Arc;

use nara_core::{Color, Mat3, Vec2};

use crate::material::{AlphaMode, Material2dAsset, SamplerDescriptor};
#[cfg(all(feature = "shader-reflect", not(target_family = "wasm")))]
use crate::material::{Material2dDeclaration, Material2dGeneration, MaterialParameters, Vec4};
use crate::sprite_render::SpriteTileChunk;
use crate::sprite_render::batching::{
    PreparedMaterial2d, SpriteBatchKind, SpriteInstance, SpriteMaterialKey,
};
use crate::tilemap::{DirtyTileChunk, TileCoord};
use nara_render_core::{RenderTarget, RenderViewId, ViewMapping2d};

use super::*;

#[test]
fn interleaved_batches_keep_painter_order_and_share_a_chunk_buffer_range() {
    let views = [
        view(
            RenderTarget::PrimaryWindow,
            0,
            0,
            ViewLoadOp::Clear(Color::BLACK),
        ),
        view(RenderTarget::PrimaryWindow, 1, 4, ViewLoadOp::Load),
    ];
    let world_quads = [
        SpriteInstance::axis_aligned(Vec2::ZERO, Vec2::ONE, Color::WHITE),
        SpriteInstance::axis_aligned(Vec2::ZERO, Vec2::ONE, Color::BLACK),
    ];
    let chunk = tile_chunk(&views[0], 0, 1, world_quads);
    let second_run = SpriteTileChunk {
        first_instance: 1,
        ..chunk.clone()
    };
    let other_view = SpriteTileChunk {
        view: views[1].id,
        ..chunk.clone()
    };
    let batches = [
        batch(&views[0], 0, Color::WHITE, Some(chunk.clone())),
        batch(&views[1], 1, Color::WHITE, None),
        batch(&views[0], 0, Color::BLACK, None),
        batch(&views[0], 0, Color::BLACK, Some(second_run)),
        batch(&views[1], 1, Color::WHITE, Some(other_view)),
    ];
    let (canvas, sprites) = (CanvasViews::default(), SpriteBatches::default());
    let geometry = FrameGeometry::collect(
        Default::default(),
        &views,
        batches
            .iter()
            .enumerate()
            .map(|(index, batch)| (batch.view_index, DrawPosition(index, 0), batch)),
        &[],
        (&canvas, &sprites),
    )
    .unwrap();
    let first = &geometry.views[0].batches;
    assert_eq!(first[0].source_index, 0);
    assert_eq!(first[1].source_index, 2);
    assert_eq!(first[2].source_index, 3);
    assert_eq!(first[0].instances, 0..1);
    assert_eq!(first[1].instances, 1..2);
    assert_eq!(first[2].instances, 1..2);
    assert_eq!(geometry.views[1].batches[0].instances, 0..1);
    assert_eq!(geometry.views[1].batches[1].instances, 0..1);
    assert!(Arc::ptr_eq(
        &chunk.geometry,
        &batches[4].tile_chunk.as_ref().unwrap().geometry
    ));
    assert_eq!(geometry.dynamic.len(), 2);
    let storage = (geometry.dynamic.as_ptr(), first.as_ptr());
    let reused = FrameGeometry::collect(
        geometry,
        &views,
        batches
            .iter()
            .enumerate()
            .map(|(index, batch)| (batch.view_index, DrawPosition(index, 0), batch)),
        &[],
        (&canvas, &sprites),
    )
    .unwrap();
    assert_eq!(
        storage,
        (reused.dynamic.as_ptr(), reused.views[0].batches.as_ptr())
    );
    assert_eq!(reused.dynamic.len(), 2);
    assert_eq!(reused.views[0].batches.len(), 3);

    let mut foreign_chunk = batches[0].clone();
    foreign_chunk.view_index = 1;
    foreign_chunk.view_order = views[1].order;
    assert!(matches!(
        FrameGeometry::collect(
            Default::default(),
            &views,
            [(foreign_chunk.view_index, DrawPosition(0, 0), &foreign_chunk)],
            &[],
            (&canvas, &sprites),
        ),
        Err(WgpuRenderError::InvalidTarget(_))
    ));
    let mut overrun = batches[3].clone();
    overrun.instances = overrun
        .instances
        .iter()
        .copied()
        .chain([world_quads[0]])
        .collect();
    assert!(matches!(
        FrameGeometry::collect(
            Default::default(),
            &views,
            [(overrun.view_index, DrawPosition(0, 0), &overrun)],
            &[],
            (&canvas, &sprites),
        ),
        Err(WgpuRenderError::InvalidTarget(_))
    ));
}

#[test]
fn unlit_views_keep_configured_gi_reasons_and_report_unsupported_solvers_first() {
    use crate::{
        Gi2dFallbackReason as Reason, Gi2dSolver,
        lighting::{LightingSources, LightingView2d},
    };
    let view = view(RenderTarget::PrimaryWindow, 0, 0, ViewLoadOp::Load);
    let world = World::new();
    let mut settings = LightingView2d::capture(&world, &view);
    settings.gi.enabled = true;
    let mut lighting = ViewLighting {
        tier: LightingTier::Unlit,
        ..Default::default()
    };
    for (solver, configured, without_snapshot) in [
        (
            Gi2dSolver::RadianceCascades,
            Reason::FormatUnsupported,
            Reason::NoCompute,
        ),
        (Gi2dSolver::Holographic, Reason::Disabled, Reason::Disabled),
    ] {
        settings.gi.solver = solver;
        lighting.set_snapshot(None);
        let outcome = lighting.gi_diagnostics(settings.gi, LightingTier::Unlit);
        assert_eq!(outcome.status.solver, solver);
        assert_eq!(outcome.status.fallback, Some(without_snapshot));
        let mut snapshot = LightingSources::capture(&world)
            .for_view_or_neutral(&view, settings)
            .unwrap();
        let mut outcome = snapshot.gi().outcome;
        outcome.status.solver = solver;
        outcome.status.fallback = Some(configured);
        snapshot.set_gi_outcome(outcome);
        lighting.set_snapshot(Some(snapshot));
        assert!(lighting.snapshot.is_none());
        assert_eq!(
            lighting.gi_diagnostics(settings.gi, LightingTier::Tiled),
            outcome
        );
    }
}

#[test]
fn forward_msaa_and_raster_keep_default_receivers_batched() {
    use crate::lighting::LightingSources;
    use crate::sprite_render::surface::CapturedSurface2d;

    let view = view(RenderTarget::PrimaryWindow, 0, 0, ViewLoadOp::Load);
    let mut world = World::new();
    let owners: Arc<[nara_ecs::Entity]> = (0..256).map(|_| world.spawn_empty().id()).collect();
    let snapshot = LightingSources::capture(&world).for_view_or_neutral(
        &view,
        crate::lighting::LightingView2d::capture(&world, &view),
    );
    let mut batch = batch(&view, 0, Color::WHITE, None);
    batch.instances = vec![batch.instances[0]; owners.len()].into();
    let mut sprites = SpriteBatches::default();
    sprites.replace(vec![batch]);
    sprites.painter_orders = (0..owners.len())
        .map(|index| crate::sprite::PainterOrder {
            z: index as f32,
            ..Default::default()
        })
        .collect();
    sprites.owners = Some(owners.clone());
    let canvas = CanvasViews::default();
    for (tier, msaa) in [
        (LightingTier::Tiled, ViewMsaa::X4),
        (LightingTier::Raster, ViewMsaa::Off),
    ] {
        let lighting = ViewLighting {
            snapshot: snapshot.clone(),
            tier,
            msaa,
            hdr: true,
            ..Default::default()
        };
        assert!(lighting.forward());
        let collect = |sprites: &SpriteBatches| {
            FrameGeometry::collect(
                Default::default(),
                &[view],
                [(0, DrawPosition(0, 0), &sprites.as_slice()[0])],
                std::slice::from_ref(&lighting),
                (&canvas, sprites),
            )
            .unwrap()
        };
        let geometry = collect(&sprites);
        let prepared = &geometry.views[0];
        assert_eq!(prepared.batches.len(), 1);
        assert_eq!(prepared.batches[0].instances, 0..256);
        let default = CapturedSurface2d::default();
        let (record, _) =
            prepared
                .receiver_query
                .sprite_record(&sprites, DrawPosition(0, 255), &default, false);
        assert_eq!(record.receiver[..2], [0, 0]);
        assert_eq!(record.surface[0], 0.0);

        let mut authored = sprites.clone();
        let surfaces = Arc::make_mut(&mut authored.surfaces);
        surfaces.insert(
            owners[0],
            CapturedSurface2d {
                authored: true,
                ..default.clone()
            },
        );
        for &owner in &owners[2..4] {
            surfaces.insert(
                owner,
                CapturedSurface2d {
                    authored: true,
                    emission: [0.3, 0.0, 0.0, 0.0],
                    ..default.clone()
                },
            );
        }
        let geometry = collect(&authored);
        let ranges: Vec<_> = geometry.views[0]
            .batches
            .iter()
            .map(|draw| draw.instances.clone())
            .collect();
        assert_eq!(ranges, [0..2, 2..4, 4..256]);
    }
}

#[test]
fn recording_reuses_each_targets_planned_lighting() {
    use crate::lighting::{Lighting2d, LightingDefaults2d};
    use crate::sprite_render::scene::{ExtractedScene2d, SceneCapture};
    use nara_ecs::FromWorld;
    use nara_render_core::{
        Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImagePacket,
        build_image_render_frame_packet,
    };

    let mut world = World::new();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let make_target = || {
        let extent = Extent2d::new(4, 4).unwrap();
        let image = RenderImage2d::allocate_handle().unwrap();
        let packet = RenderImagePacket::new(image, extent).unwrap();
        let view = view(
            RenderTarget::Image(image),
            0,
            0,
            ViewLoadOp::Clear(Color::BLACK),
        );
        let mut views = ExtractedViews::default();
        views.push(view);
        build_image_render_frame_packet(generation, 1, &views, packet)
            .unwrap()
            .unwrap()
    };
    let first = make_target();
    let second = make_target();
    let update_ambient = |world: &mut World, ambient| {
        world.insert_resource(LightingDefaults2d(Lighting2d { ambient }));
    };
    let capture = |pass: &SpriteTilePass| {
        pass.active().view_lighting[0]
            .snapshot
            .as_ref()
            .unwrap()
            .ambient()
    };
    let mut pass = SpriteTilePass::default();
    use nara_scene::{EnvironmentFrame3d, EnvironmentHistory3d, WindPhase3d, WorldWind3d};
    let wind = WorldWind3d {
        direction: Vec2::X,
        speed: 8.0,
        ..Default::default()
    };
    let phase = WindPhase3d::at_time(&wind, 3.0);
    world.spawn(wind);
    world.insert_resource(phase);
    world.init_resource::<ExtractedScene2d>();
    let mut scene = SceneCapture::from_world(&mut world);
    pass.begin_frame_extraction(&world, &[&first, &second], true);
    for (index, (packet, channel)) in [(&first, 0.25), (&second, 0.5)].into_iter().enumerate() {
        let mut environment = EnvironmentFrame3d {
            wind,
            wind_phase: phase,
            ..Default::default()
        };
        if index == 1 {
            environment.wind.speed = 2.0;
            world.insert_resource(EnvironmentHistory3d::new(environment));
        }
        let mut batches = SpriteBatches::default();
        batches.replace(vec![batch(&packet.views()[0], 0, Color::WHITE, None)]);
        world.insert_resource(batches);
        update_ambient(&mut world, Color::rgb(channel, 0.0, 0.0));
        let mut views = ExtractedViews::default();
        views.push(packet.views()[0]);
        world.insert_resource(views);
        scene.capture(&mut world);
        update_ambient(&mut world, Color::WHITE);
        pass.extract(&world, packet, &|_, _| false);
        assert_eq!(capture(&pass).x, channel);
        assert_eq!(
            pass.active().globals,
            nara_render_data::GlobalShaderParams::from_environment(&environment, [0.0; 3])
        );
    }
    pass.finish_frame_extraction(true);
}

fn cooked_color_material() -> Arc<PreparedMaterial2d> {
    let id = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let binding = Material2dAsset::from_cooked(&fixture::color(id, [1.0, 0.25, 0.5, 0.75]))
        .unwrap()
        .bind_cooked_shader(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/sprite_hook.txt"
        )))
        .unwrap();
    Arc::new(PreparedMaterial2d {
        binding,
        textures: Vec::new(),
    })
}

#[test]
fn stock_mesh_admission_rejections_are_deduplicated_across_frames() {
    use crate::mesh2d::WebGpuFallbackPolicy;
    use nara_render_core::gpu::{DeviceLifecycle, PipelineRequirementViolation};
    let epoch = DeviceLifecycle::default().begin_request().unwrap();
    let material = cooked_color_material();
    let generation = material.binding.generation();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let alpha = generation.declaration().alpha_mode();
    let draw = DrawPipelineKey::new((format, false, false), alpha, Projection::Mesh, false);
    let key = pipeline::CustomPipelineKey::new(draw, generation);
    for error in [
        WgpuRenderError::PipelineRequirements {
            label: "nara_material_2d",
            violation: PipelineRequirementViolation::VertexBuffers {
                required: 3,
                available: 2,
            },
        },
        WgpuRenderError::Device("unsupported attachment".into()),
        WgpuRenderError::InvalidTarget("unsupported blending"),
        WgpuRenderError::Capacity("2D draw uniform"),
    ] {
        let diagnostics = MaterialDrawDiagnostics2d::default();
        let reject = |frame, policy| {
            diagnostics.push(
                key,
                frame,
                MaterialDrawDiagnostic2d {
                    epoch,
                    generation: generation.clone(),
                    error: error.clone(),
                    stage: MaterialDrawStage2d::Mesh {
                        entity: nara_ecs::Entity::PLACEHOLDER,
                        policy,
                        reason: MeshMaterialFailure2d::PipelineRejected,
                    },
                    format,
                    alpha,
                    mixed: false,
                },
            );
        };
        for frame in 0..512 {
            reject(frame, WebGpuFallbackPolicy::Stock);
        }
        assert_eq!(diagnostics.take().len(), 1);
        reject(512, WebGpuFallbackPolicy::Stock);
        assert!(diagnostics.take().is_empty());
        reject(512, WebGpuFallbackPolicy::Require);
        assert_eq!(diagnostics.take().len(), 1);
        assert_eq!(diagnostics.dropped(), 0);
    }
}

#[test]
fn material_uniform_upload_shares_exact_parameters_but_preserves_each_view() {
    let views = [
        view(
            RenderTarget::PrimaryWindow,
            0,
            0,
            ViewLoadOp::Clear(Color::BLACK),
        ),
        view(RenderTarget::PrimaryWindow, 1, 4, ViewLoadOp::Load),
    ];
    let material = cooked_color_material();
    let quad = SpriteInstance::axis_aligned(Vec2::ZERO, Vec2::ONE, Color::WHITE);
    let mut batches = [
        batch(
            &views[0],
            0,
            Color::WHITE,
            Some(tile_chunk(&views[0], 0, 1, [quad])),
        ),
        batch(&views[1], 1, Color::WHITE, None),
    ];
    for batch in &mut batches {
        batch.material_extension = Some(Arc::clone(&material));
    }
    let (canvas, sprites) = (CanvasViews::default(), SpriteBatches::default());
    let mut geometry = FrameGeometry::collect(
        Default::default(),
        &views,
        batches
            .iter()
            .enumerate()
            .map(|(index, batch)| (batch.view_index, DrawPosition(index, 0), batch)),
        &[],
        (&canvas, &sprites),
    )
    .unwrap();
    let mut bytes = Vec::new();
    pack_uniforms(
        &mut bytes,
        &mut geometry,
        |draw| &batches[draw.source_index],
        &views,
        (None, Default::default()),
        Projection::TileImmediate,
        256,
    )
    .unwrap();
    let [first, second] = &geometry.views[..] else {
        panic!("two test views")
    };
    assert_eq!(first.uniform_offset, Some(0));
    assert_eq!(first.batches[0].uniform_offset, Some(512));
    assert_eq!(second.uniform_offset, Some(768));
    assert_eq!(second.batches[0].uniform_offset, Some(512));
    let uniform_bytes = material.binding.uniform_bytes();
    assert_eq!(&bytes[512..512 + uniform_bytes.len()], uniform_bytes);
    assert_eq!(
        &bytes[768..],
        bytemuck::bytes_of(&WgpuViewUniform::capture(&views[1], None).unwrap()),
    );
}

#[cfg(all(feature = "shader-reflect", not(target_family = "wasm")))]
#[derive(MaterialParameters)]
#[material(crate = crate::material)]
struct Tint {
    #[material(id = "color")]
    rgba: Vec4,
}

#[cfg(all(feature = "shader-reflect", not(target_family = "wasm")))]
fn tint_shader(color: &str) -> String {
    format!(
        "fn material_fragment(sampled: vec4<f32>, tint: vec4<f32>, uv: vec2<f32>) -> vec4<f32> {{ return {color}; }}"
    )
}

fn view(target: RenderTarget, order: i32, x: u32, load: ViewLoadOp) -> ExtractedView {
    let viewport = ViewportRect::new(x, 0, 4, 4).unwrap();
    ExtractedView {
        view_layers: nara_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: nara_ecs::Entity::PLACEHOLDER,
        target,
        viewport,
        mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
            .unwrap()
            .into(),
        order,
        load,
    }
}

fn tile_chunk(
    view: &ExtractedView,
    x: i32,
    revision: u64,
    geometry: impl Into<Arc<[SpriteInstance]>>,
) -> SpriteTileChunk {
    SpriteTileChunk {
        view: view.id,
        entity: nara_ecs::Entity::PLACEHOLDER,
        change: DirtyTileChunk {
            coord: TileCoord::new(x, 0).chunk(),
            revision,
        },
        geometry: geometry.into(),
        first_instance: 0,
        world_translation: Vec2::ZERO,
    }
}

fn batch(
    view: &ExtractedView,
    index: usize,
    color: Color,
    tile_chunk: Option<SpriteTileChunk>,
) -> SpriteBatch {
    SpriteBatch {
        view_index: index,
        view_order: view.order,
        target: view.target,
        kind: if tile_chunk.is_some() {
            SpriteBatchKind::Tilemap
        } else {
            SpriteBatchKind::Sprite
        },
        unlit: false,
        layer: 0,
        sort_key: 0,
        material: SpriteMaterialKey {
            glyph: None,
            sampler: SamplerDescriptor::NEAREST_CLAMP,
            alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Straight),
        },
        image: None,
        normal_map: NormalMapState::Absent,
        material_extension: None,
        instances: vec![SpriteInstance::axis_aligned(Vec2::ZERO, Vec2::ONE, color)].into(),
        tile_chunk,
    }
}

mod capture;
mod promotion;

#[cfg(not(target_family = "wasm"))]
mod native;

#[test]
fn sprite_staging_reclaims_spikes_even_with_no_targets() {
    let mut geometry = FrameGeometry::default();
    geometry.dynamic.reserve(65536);
    geometry.normals.reserve(65536);
    geometry.trails.reserve(65536);
    geometry.views.push(Default::default());
    geometry.views[0].batches.reserve(65536);
    geometry.material_offsets.reserve(65536);
    geometry.shifted_views.reserve(65536);
    geometry.chunks.reserve(65536);
    // A busy first target followed by an empty one still counts as a busy frame.
    geometry
        .material_offsets
        .extend((0..50_000).map(|i| (i, 0)));
    geometry.finish_target();
    geometry.material_offsets.clear();
    geometry.finish_target();
    geometry.finish_frame();
    for _ in 1..63 {
        geometry.finish_frame();
    }
    assert_eq!(geometry.dynamic.capacity(), 65536);
    assert_eq!(geometry.views[0].batches.capacity(), 65536);
    geometry.finish_frame();
    assert_eq!(geometry.dynamic.capacity(), 16384);
    assert_eq!(geometry.normals.capacity(), 16384);
    assert_eq!(geometry.trails.capacity(), 16384);
    assert_eq!(geometry.views[0].batches.capacity(), 16384);
    assert!(geometry.shifted_views.capacity() < 32768);
    assert!(geometry.chunks.capacity() < 32768);
    assert!(geometry.material_offsets.capacity() >= 65536);
    geometry.finish_frame();
    assert!(geometry.material_offsets.capacity() < 32768);
}

#[test]
fn material_fallback_reapplies_current_overrides_to_the_validated_sprite_layout() {
    use crate::material::combat_fx::{FlashWhite, Outline, flash_white, outline};
    use nara_render_data::{
        MaterialAnimationTarget, MaterialParameterOverrides, MaterialParameterValue,
    };
    let base = flash_white(FlashWhite {
        flash_color: Color::WHITE,
        flash_amount: 0.125,
    })
    .unwrap();
    let mut overrides = MaterialParameterOverrides::default();
    let field = MaterialAnimationTarget::ShaderParameter("flash_amount".into());
    overrides
        .set(field.clone(), MaterialParameterValue::F32(0.5))
        .unwrap();
    let validated = base.capture_overrides(&overrides);
    let incompatible = outline(Outline {
        outline_color: Color::WHITE,
        thickness_uv: Vec2::ONE,
    })
    .unwrap();
    overrides
        .set(field, MaterialParameterValue::F32(0.875))
        .unwrap();
    let candidate = incompatible.capture_overrides(&overrides);
    let updated = validated.fallback_binding(&candidate).unwrap();
    assert_eq!(
        updated.uniform_bytes(),
        base.with_overrides(&overrides).uniform_bytes()
    );
    assert_ne!(updated.uniform_bytes(), validated.uniform_bytes());
    let restored = validated.fallback_binding(&incompatible).unwrap();
    assert_eq!(restored.uniform_bytes(), base.uniform_bytes());
}

#[test]
fn collect_2d_mip_demands_includes_captured_surfaces_and_auxiliary_meshes() {
    use crate::mesh2d::{
        Mesh2d, Mesh2dAsset, Mesh2dVertex,
        extract::{ExtractedMesh2d, ExtractedMeshes2d},
    };
    use crate::sprite::PainterOrder;
    use crate::sprite_render::{
        NormalMapState, PreparedTexture2d,
        scene::ExtractedScene2d,
        subtrees::{ExtractedMultiMesh2d, ExtractedSubtrees},
        surface::CapturedSurface2d,
    };
    use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
    use nara_render_core::{
        Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImagePacket,
        build_image_render_frame_packet, image::PreparedImageResource,
    };
    use nara_render_data::{MultiMesh2d, MultiMesh2dInstance, MultiMesh2dInstances, RenderLayers};

    let make_prepared = |seed: u8| -> PreparedImageResource {
        let extent = ImageExtent::new(64, 64);
        let mips = extent.mip_level_count();
        let mut bytes = Vec::new();
        for level in 0..mips {
            let ext = extent.mip_extent(level).unwrap();
            bytes.extend_from_slice(&[seed, 42, 84, 255].repeat(ext.pixel_count() as usize));
        }
        let img = ImageAsset::with_mips(
            extent,
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            mips,
            bytes,
        )
        .unwrap();
        PreparedImageResource::from_image(&img)
    };

    let sprite_spec = make_prepared(11);
    let sprite_mask = make_prepared(22);
    let mesh_albedo = make_prepared(33);
    let mesh_spec = make_prepared(44);
    let multi_albedo = make_prepared(55);
    let multi_mask = make_prepared(66);

    let mut world = World::new();
    let owner = world.spawn_empty().id();
    let mesh_entity = world.spawn_empty().id();
    let multi_entity = world.spawn_empty().id();

    let extent = Extent2d::new(128, 128).unwrap();
    let image = RenderImage2d::allocate_handle().unwrap();
    let target = RenderImagePacket::new(image, extent).unwrap();
    let v = view(
        RenderTarget::Image(image),
        0,
        0,
        ViewLoadOp::Clear(Color::BLACK),
    );
    let mut views = ExtractedViews::default();
    views.push(v);
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        target,
    )
    .unwrap()
    .unwrap();

    // 1. Sprite batch with companion CapturedSurface2d specular_map + mask_map.
    let mut batches = SpriteBatches::default();
    batches.replace(vec![batch(&v, 0, Color::WHITE, None)]);
    batches.owners = Some(Arc::from([owner]));
    Arc::make_mut(&mut batches.surfaces).insert(
        owner,
        CapturedSurface2d {
            authored: true,
            specular_map: Some(sprite_spec.clone()),
            mask_map: Some(sprite_mask.clone()),
            ..Default::default()
        },
    );
    world.insert_resource(batches);

    // 2. Auxiliary Mesh2d with texture + companion specular_map.
    let vertices = [
        Vec2::new(-0.5, -0.5),
        Vec2::new(0.5, -0.5),
        Vec2::new(0.5, 0.5),
        Vec2::new(-0.5, 0.5),
    ]
    .map(|position| Mesh2dVertex {
        position,
        uv: Vec2::ZERO,
        color: [1.0; 4],
    });
    let geometry = Mesh2dAsset::new(vertices.to_vec(), vec![0, 1, 2, 0, 2, 3]).unwrap();
    let mesh_handle = nara_asset::allocate_anonymous_handle().unwrap();
    world.insert_resource(ExtractedMeshes2d(vec![ExtractedMesh2d {
        entity: mesh_entity,
        instance: Mesh2d::new(mesh_handle),
        material: None,
        capture: None,
        geometry,
        revision: nara_asset::Assets::default().slot_revision(mesh_handle),
        image: Some(PreparedTexture2d::Inline(mesh_albedo.clone())),
        affine: nara_core::Affine2::IDENTITY,
        order: PainterOrder::default(),
        sort_offset: None,
        layers: RenderLayers::DEFAULT,
        unlit: false,
        pickable: false,
        palette: None,
        normal: NormalMapState::Absent,
        normal_scale: 1.0,
        surface: CapturedSurface2d {
            authored: true,
            specular_map: Some(mesh_spec.clone()),
            ..Default::default()
        },
    }]));

    // 3. Auxiliary MultiMesh2d with texture + companion mask_map.
    let multi_mesh = MultiMesh2d {
        instances: MultiMesh2dInstances::new(vec![MultiMesh2dInstance::default()]).unwrap(),
        ..Default::default()
    };
    world.insert_resource(ExtractedSubtrees {
        multi_meshes: vec![ExtractedMultiMesh2d {
            entity: multi_entity,
            mesh: multi_mesh,
            affine: nara_core::Affine2::IDENTITY,
            order: PainterOrder::default(),
            sort_offset: None,
            layers: RenderLayers::DEFAULT,
            unlit: false,
            texture: Some(PreparedTexture2d::Inline(multi_albedo.clone())),
            normal: NormalMapState::Absent,
            surface: CapturedSurface2d {
                authored: true,
                mask_map: Some(multi_mask.clone()),
                ..Default::default()
            },
        }],
        ..Default::default()
    });
    world.init_resource::<ExtractedScene2d>();

    let mut pass = SpriteTilePass::default();
    pass.begin_frame_extraction(&world, &[&packet], true);
    pass.extract(&world, &packet, &|_, _| false);
    let mut demands = Vec::new();
    pass.collect_mip_demands(&mut demands);
    let hashes: std::collections::HashSet<_> = demands.iter().map(|d| d.hash).collect();

    for (label, res) in [
        ("sprite specular_map", &sprite_spec),
        ("sprite mask_map", &sprite_mask),
        ("auxiliary Mesh2d image", &mesh_albedo),
        ("auxiliary Mesh2d specular_map", &mesh_spec),
        ("auxiliary MultiMesh2d texture", &multi_albedo),
        ("auxiliary MultiMesh2d mask_map", &multi_mask),
    ] {
        assert!(
            hashes.contains(&res.content_hash()),
            "collect_2d_mip_demands must include {label}"
        );
    }
}

#[path = "../../../../fixtures/material.rs"]
mod fixture;
