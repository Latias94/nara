use std::{sync::Arc, time::Duration};

use nara_core::{Vec2, Vec3};
use nara_gi_3d::SsilSettings;
use nara_render_3d::{
    Camera, CameraLightingCut3d, FeatureDescriptor, FeatureFlags, MsaaSamples, Render3dShared,
    RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dStage, ViewBlackboard,
};
use nara_render_core::gpu::{RasterPipeline, WgpuRenderError};
use nara_scene::spatial::GlobalTransform;
use nara_world_3d::{FoliageField3d, Heightfield3dAsset, Terrain3d, install_world_3d_features};

use super::{
    ddgi::{sample_floor, volume},
    screen_space::cornell,
    support::{RenderTest, vulkan},
};

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn opaque_history_captures_after_opaque_depth_with_terrain_foliage_and_gi() {
    let gpu = vulkan();
    for msaa in [MsaaSamples::Off, MsaaSamples::X4] {
        let readback = gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("opaque history sample"),
            size: 16,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut scene = RenderTest::new(|pass| {
            install_world_3d_features(pass);
            pass.register_feature(DepthMarker(None));
            pass.register_feature(HistorySample(readback.clone()));
        });
        scene.world.entity_mut(scene.camera).insert((
            Camera {
                pipeline: nara_render_data::CameraPipeline::Pbr3d(
                    nara_render_data::Pbr3dCameraConfig {
                        msaa,
                        ..Default::default()
                    },
                ),

                ..Camera::pbr_3d()
            },
            SsilSettings::default(),
            volume(),
        ));
        let field = Arc::new(Heightfield3dAsset::flat(17, 17, Vec2::splat(10.0), 0.0).unwrap());
        scene
            .world
            .spawn((Terrain3d::new(field.clone()), GlobalTransform::IDENTITY));
        scene
            .world
            .spawn((FoliageField3d::new(field), GlobalTransform::IDENTITY));
        scene.draw();
        let frame = scene.draw();
        let passes = frame.passes();
        let after_opaque = passes
            .iter()
            .position(|&pass| pass == "3d.opaque_sky")
            .unwrap();
        let history = passes
            .iter()
            .position(|&pass| pass == "3d.opaque_history")
            .unwrap();
        assert!(after_opaque < history, "{msaa:?}: {passes:?}");
        if msaa == MsaaSamples::X4 {
            assert!(passes[after_opaque + 1..history].contains(&"3d.depth_resolve"));
        }
        let status = scene.gi_status();
        assert!(
            status.ssil_active && status.diffuse_probes_active,
            "{status:?}"
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let slice = readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |result| tx.send(result).unwrap());
        gpu.device()
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(Duration::from_secs(10)),
            })
            .unwrap();
        rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
        let bytes = slice.get_mapped_range().unwrap();
        let red = u16::from_le_bytes(bytes[0..2].try_into().unwrap());
        let depth = f32::from_le_bytes(bytes[8..12].try_into().unwrap());
        assert_eq!(red, 0x3c00, "{msaa:?} opaque history marker radiance");
        assert!(
            (depth - 0.9).abs() < 0.0001,
            "{msaa:?} opaque history marker depth: {depth}"
        );
        frame.save(&format!("terrain_foliage_gi_{msaa:?}"));
    }
}

struct DepthMarker(Option<wgpu::RenderPipeline>);

impl RenderFeature3d for DepthMarker {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        self.0.get_or_insert_with(|| {
            let device = gpu.device();
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("post-depth marker"),
                source: wgpu::ShaderSource::Wgsl(r"
                    @vertex fn vs_fullscreen(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                        return vec4f(array(vec2f(-1., -1.), vec2f(3., -1.), vec2f(-1., 3.))[i], 0.9, 1.);
                    }
                    @fragment fn fs() -> @location(0) vec4f { return vec4f(1., 0., 1., 1.); }
                ".into()),
            });
            RasterPipeline {
                samples: view.sample_count,
                depth: Some(wgpu::DepthStencilState {
                    format: view.depth_format,
                    depth_write_enabled: Some(true),
                    depth_compare: Some(wgpu::CompareFunction::Always),
                    stencil: Default::default(),
                    bias: Default::default(),
                }),
                ..RasterPipeline::fullscreen("post-depth marker", &shader, "fs", &[Some(view.color_format.into())])
            }.create(device)
        });
        Ok(())
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        _: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        pass.set_pipeline(self.0.as_ref().unwrap());
        pass.set_scissor_rect(296, 190, 12, 12);
        pass.draw(0..3, 0..1);
        Ok(())
    }
}

struct HistorySample(wgpu::Buffer);

impl RenderFeature3d for HistorySample {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::EARLY_COMPUTE | FeatureFlags::COMPUTE_ONLY,
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }
    }

    fn compute(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let requests = Render3dShared::opaque_history_descriptors(view.attachment_extent)
            .map(|(slot, desc)| (slot, desc, false));
        let [color, depth] = gpu.prepare_history_group(view.view.id, requests)?;
        let (Some(color), Some(depth)) = (color.prev.cloned(), depth.prev.cloned()) else {
            return Ok(());
        };
        for (offset, sample) in [(0, color), (8, depth)] {
            gpu.encoder().copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    origin: wgpu::Origin3d {
                        x: 302,
                        y: 196,
                        z: 0,
                    },
                    ..sample.texture().as_image_copy()
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.0,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset,
                        bytes_per_row: None,
                        rows_per_image: None,
                    },
                },
                wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
            );
        }
        Ok(())
    }
}

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn pure_origin_rebase_preserves_ssil_with_and_without_ddgi() {
    for ddgi in [false, true] {
        let make_scene = || {
            let mut scene = RenderTest::new(|_| {});
            cornell(&mut scene.world);
            let mut camera = scene.world.entity_mut(scene.camera);
            camera.insert(SsilSettings {
                intensity: 1.7,
                radius: 2.8,
                temporal_blend: 0.25,
                ..Default::default()
            });
            if ddgi {
                camera.insert(volume());
            }
            for _ in 0..13 {
                scene.draw();
            }
            scene
        };
        let mut control = make_scene();
        let expected = control.draw();
        let mut rebased = make_scene();
        let shift = Vec3::new(-24.0, 0.0, 12.0);
        rebased.rebase(shift);
        let actual = rebased.draw();
        let expected_floor = sample_floor(&expected, Vec3::ZERO);
        let actual_floor = sample_floor(&actual, shift);
        assert!(
            (expected_floor - actual_floor).abs() < 2.0,
            "DDGI={ddgi}: {expected_floor} vs {actual_floor}"
        );
        rebased
            .world
            .entity_mut(rebased.camera)
            .insert(CameraLightingCut3d::default());
        let cut = sample_floor(&rebased.draw(), shift);
        assert!(
            actual_floor > cut + 4.0,
            "DDGI={ddgi}: rebased {actual_floor}, cut {cut}"
        );
    }
}
