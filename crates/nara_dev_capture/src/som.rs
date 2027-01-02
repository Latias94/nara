use crate::{
    CaptureError, FrozenCaptureSnapshot, SomCoverageStats, SomDrawKind, SomHitSummary,
    snapshot::{Draw, Surface},
    why::Lens,
};
use nara_asset::image::{AddressMode, FilterMode, ImageColorSpace, ImageFlags};
use nara_asset::{AlphaMode, BlendMode};
use nara_render_core::{
    ExtractedView,
    gpu::{
        GraphResourceKey, RenderPassContext, RenderViewPass, ViewGraph, ViewPassResources,
        ViewStepId, WgpuRenderError,
    },
    graph::PassId,
};
use std::collections::{BTreeMap, HashMap};
use wgpu::{TextureFormat as Format, util::DeviceExt};

pub(crate) mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));

    #[test]
    fn capture_shader_keeps_pipeline_entry_points() {
        let (_, shader) = ALL_BUILTINS
            .iter()
            .find(|(name, _)| *name == "ENTITY_ID")
            .unwrap();
        assert!(shader.contains("fn vs(") && shader.contains("fn fs("));
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Phase {
    Solid,
    Over,
    Additive,
}
impl Phase {
    fn of(surface: &Surface) -> Self {
        match surface.alpha {
            AlphaMode::Blend(BlendMode::Additive) => Self::Additive,
            AlphaMode::Blend(_) => Self::Over,
            _ => Self::Solid,
        }
    }
}
pub(crate) fn texture_key(s: &Surface) -> impl Eq + std::hash::Hash + use<> {
    (
        Phase::of(s),
        s.image.as_ref().map(|i| i.content_hash()),
        s.sampler,
    )
}
pub(crate) fn hit_bytes(d: &Draw) -> u64 {
    size_of::<SomHitSummary>() as u64
        + d.key
            .as_ref()
            .map_or(0, |k| k.address.entity_uuid.len() as u64)
        + d.name.as_ref().map_or(0, |s| s.len() as u64)
}
const PASS: PassId = PassId("nara.dev.capture");
pub(crate) const STRIDE: u64 = 64;

pub(crate) struct Raster {
    pub ids: Option<wgpu::Texture>,
    pub normals: Option<wgpu::Texture>,
    pub depth: wgpu::Texture,
    bytes: Vec<u8>,
    batches: Vec<(std::ops::Range<u32>, Surface)>,
}
impl Raster {
    pub fn prepare(
        device: &wgpu::Device,
        snapshot: &FrozenCaptureSnapshot,
        lens: Lens,
        aovs: &std::collections::BTreeSet<crate::CaptureAovKind>,
        size: wgpu::Extent3d,
    ) -> Result<(Self, SomCoverageStats), CaptureError> {
        let limits = device.limits();
        for draw in &snapshot.draws {
            if let Some(image) = &draw.surface.image {
                let extent = image.extent();
                if extent.width.min(extent.height) == 0
                    || extent.width.max(extent.height) > limits.max_texture_dimension_2d
                {
                    return Err(CaptureError::Invalid(
                        "source texture exceeds device limits",
                    ));
                }
            }
        }
        let mut visible: Vec<_> = snapshot
            .draws
            .iter()
            .enumerate()
            .filter(|(_, d)| lens.submitted(d))
            .map(|(index, d)| {
                let depth = (!lens.flat && d.surface.alpha.is_blended()).then(|| lens.depth(d));
                (index, d, depth)
            })
            .collect();
        // Flat views have one constant depth and interleave all materials in painter order.
        // 3D uses a stable solid phase followed by back-to-front transparency.
        if !lens.flat {
            visible.sort_by(|(_, _, a), (_, _, b)| match (a, b) {
                (Some(a), Some(b)) => b.total_cmp(a),
                _ => a.is_some().cmp(&b.is_some()),
            });
        }
        let count = visible.iter().try_fold(0u64, |total, (_, d, _)| {
            total.checked_add(d.geometry.vertex_count() as u64)
        });
        let Some(count) =
            count.filter(|&n| n <= u64::from(u32::MAX) && n <= limits.max_buffer_size / STRIDE)
        else {
            return Err(CaptureError::Invalid("capture exceeds vertex buffer limit"));
        };
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(
                (count * STRIDE)
                    .try_into()
                    .map_err(|_| CaptureError::Invalid("capture buffer size overflow"))?,
            )
            .map_err(|_| CaptureError::Invalid("capture buffer allocation failed"))?;
        let attachment = |label, format| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
        };
        let mut pass = Self {
            ids: aovs
                .contains(&crate::CaptureAovKind::EntityId)
                .then(|| attachment("capture IDs", Format::R32Uint)),
            normals: aovs
                .contains(&crate::CaptureAovKind::Normal)
                .then(|| attachment("capture normals", Format::Rgba8Unorm)),
            depth: attachment("capture depth", Format::Depth32Float),
            bytes,
            batches: Vec::new(),
        };
        let mut stats = snapshot.coverage(lens.flat, lens.mask);
        let mut submitted_multi = std::collections::HashSet::new();
        let mut previous_multi = None;
        for (index, d, _) in visible {
            let multi = (d.kind == SomDrawKind::MultiMesh3d).then_some(d.entity);
            let first = multi.is_none_or(|entity| submitted_multi.insert(entity));
            let extend = multi.is_some() && multi == previous_multi;
            previous_multi = multi;
            stats.submitted_draws += u32::from(first);
            stats.submitted_instances += 1;
            if d.mapped() {
                stats.covered_draws += u32::from(first);
                stats.covered_instances += 1;
                stats.covered_2d += u32::from(d.flat());
                stats.covered_cutout_3d += u32::from(
                    !d.flat() && matches!(d.surface.alpha, nara_asset::AlphaMode::Mask { .. }),
                );
                stats.covered_skinned_3d += u32::from(d.kind == SomDrawKind::Mesh3dSkinned);
                stats.covered_multimesh_3d += u32::from(multi.is_some());
            } else {
                stats.unmapped_draws += u32::from(first)
            }
            let start = pass.bytes.len() as u64 / STRIDE;
            let end = start + d.geometry.vertex_count() as u64;
            let token = u32::try_from(index + 1)
                .map_err(|_| CaptureError::Invalid("too many capture draws"))?;
            pass.append(d, lens, token);
            if extend && let Some((range, _)) = pass.batches.last_mut() {
                range.end = end as u32
            } else {
                pass.batches
                    .push((start as u32..end as u32, d.surface.clone()));
            }
        }
        stats.complete = stats.skipped_draws == 0 && stats.unmapped_draws == 0 && !stats.truncated;
        Ok((pass, stats))
    }
    fn append(&mut self, d: &Draw, lens: Lens, token: u32) {
        let premul = d
            .surface
            .image
            .as_ref()
            .is_some_and(|i| i.flags().contains(ImageFlags::PREMULTIPLIED_ALPHA));
        let flags = u32::from(d.surface.cull)
            | u32::from(d.surface.alpha.is_blended()) << 1
            | u32::from(premul) << 2;
        let id = if d.mapped() { token } else { 0 };
        for v in d.geometry.triangles().flatten() {
            let clip = lens.clip * v.point.extend(1.);
            for value in clip
                .to_array()
                .into_iter()
                .chain(v.uv.to_array())
                .chain(v.normal.to_array())
                .chain(v.tint.to_array())
                .chain([d.surface.threshold()])
            {
                self.bytes.extend(value.to_le_bytes())
            }
            self.bytes.extend(id.to_le_bytes());
            self.bytes.extend(flags.to_le_bytes());
        }
    }
}

impl RenderViewPass for Raster {
    fn plan(&self, graph: &mut ViewGraph<'_>, _: &ExtractedView) -> Result<(), WgpuRenderError> {
        let next = graph.next_version(graph.scene_color());
        graph.add_pass(PASS, ViewStepId::new("aovs"), &[], &[next]);
        graph.set_scene_color(next);
        Ok(())
    }
    fn record(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        _: &ExtractedView,
        _: ViewStepId,
        resources: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        let color = resources.write(GraphResourceKey::SCENE_COLOR)?.target;
        let device = ctx.device;
        let mut pipelines = HashMap::new();
        let view = |tex: &wgpu::Texture| {
            tex.create_view(&wgpu::TextureViewDescriptor {
                label: Some("capture attachment"),
                ..Default::default()
            })
        };
        let normals = self.normals.as_ref().map(view);
        let ids = self.ids.as_ref().map(view);
        let depth = view(&self.depth);
        let mut groups = HashMap::new();
        let mut draws = Vec::new();
        for (range, s) in &self.batches {
            let phase = Phase::of(s);
            let pipeline = pipelines.entry(phase).or_insert_with(|| {
                pipeline(
                    device,
                    color.format,
                    phase,
                    normals.is_some(),
                    ids.is_some(),
                )
            });
            let key = texture_key(s);
            let binding = groups
                .entry(key)
                .or_insert_with(|| bind(device, ctx.queue, pipeline, s));
            draws.push((range, phase, binding.clone()));
        }
        let buffer = if self.bytes.is_empty() {
            None
        } else {
            Some(ctx.upload_buffer("capture triangles", wgpu::BufferUsages::VERTEX, &self.bytes)?)
        };
        let attachments = [Some(color.view), normals.as_ref(), ids.as_ref()].map(|view| {
            let view = view?;
            Some(wgpu::RenderPassColorAttachment {
                view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })
        });
        let mut pass = ctx.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("capture color normals IDs depth"),
            color_attachments: &attachments,
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &depth,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(1.),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            ..Default::default()
        });
        if let Some(buffer) = buffer {
            pass.set_vertex_buffer(0, buffer.slice(..));
            for (range, phase, binding) in &draws {
                pass.set_pipeline(&pipelines[phase]);
                pass.set_bind_group(0, binding, &[]);
                pass.draw((*range).clone(), 0..1);
            }
        }
        drop(pass);
        ctx.record_draw_calls(draws.len());
        Ok(())
    }
}

fn bind(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    pipeline: &wgpu::RenderPipeline,
    s: &Surface,
) -> wgpu::BindGroup {
    let (width, height, format, pixels) = if let Some(i) = &s.image {
        let mip = i.resident_base_mip();
        let f = if i.color_space() == ImageColorSpace::Srgb {
            Format::Rgba8UnormSrgb
        } else {
            Format::Rgba8Unorm
        };
        (mip.extent.width, mip.extent.height, f, mip.bytes)
    } else {
        (1, 1, Format::Rgba8Unorm, &[255u8; 4][..])
    };
    let image = device.create_texture_with_data(
        queue,
        &wgpu::TextureDescriptor {
            label: Some("capture base color"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
            texture_binding_view_dimension: None,
        },
        wgpu::util::TextureDataOrder::LayerMajor,
        pixels,
    );
    let view = image.create_view(&wgpu::TextureViewDescriptor {
        label: Some("capture base color view"),
        ..Default::default()
    });
    let filter = |f| match f {
        FilterMode::Nearest => wgpu::FilterMode::Nearest,
        FilterMode::Linear => wgpu::FilterMode::Linear,
    };
    let address = |a| match a {
        AddressMode::Repeat => wgpu::AddressMode::Repeat,
        AddressMode::MirrorRepeat => wgpu::AddressMode::MirrorRepeat,
        AddressMode::ClampToEdge => wgpu::AddressMode::ClampToEdge,
    };
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("capture sampler"),
        mag_filter: filter(s.sampler.mag_filter),
        min_filter: filter(s.sampler.min_filter),
        address_mode_u: address(s.sampler.address_mode_u),
        address_mode_v: address(s.sampler.address_mode_v),
        ..Default::default()
    });
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("capture sampled material"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(&sampler),
            },
        ],
    })
}
fn pipeline(
    device: &wgpu::Device,
    format: Format,
    phase: Phase,
    normals: bool,
    ids: bool,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("capture MRT shader"),
        source: wgpu::ShaderSource::Wgsl(builtin::ENTITY_ID.into()),
    });
    let target = |format, blend| {
        Some(wgpu::ColorTargetState {
            format,
            blend,
            write_mask: wgpu::ColorWrites::ALL,
        })
    };
    // Color is premultiplied in the shader. Surviving fragments replace ID and
    // normal without blending. Only solid and masked fragments update depth.
    let over = wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING;
    let blend = match phase {
        Phase::Solid => None,
        Phase::Over => Some(over),
        Phase::Additive => Some(wgpu::BlendState {
            color: wgpu::BlendComponent {
                dst_factor: wgpu::BlendFactor::One,
                ..over.color
            },
            ..over
        }),
    };
    let targets = [
        target(format, blend),
        target(Format::Rgba8Unorm, None).filter(|_| normals),
        target(Format::R32Uint, None).filter(|_| ids),
    ];
    let attributes = wgpu::vertex_attr_array![
        0 => Float32x4, 1 => Float32x2, 2 => Float32x3, 3 => Float32x4,
        4 => Float32, 5 => Uint32, 6 => Uint32
    ];
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("capture MRT"),
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs"),
            compilation_options: Default::default(),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: STRIDE,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &attributes,
            })],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            targets: &targets,
        }),
        primitive: Default::default(),
        depth_stencil: Some(wgpu::DepthStencilState {
            format: Format::Depth32Float,
            depth_write_enabled: Some(phase == Phase::Solid),
            depth_compare: Some(wgpu::CompareFunction::LessEqual),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}

/// Project the frozen SoM key to the same JSON address accepted by a live instance write.
/// Never query the current world here. A later edit must leave a stale capture stale.
pub fn multi_mesh_instance_address(
    hit: &SomHitSummary,
) -> Option<nara_dev_protocol::session_rpc::MultiMeshInstanceAddress> {
    let key = &hit.key;
    (hit.kind == SomDrawKind::MultiMesh3d
        && key.identity_verified
        && key.diagnostic_entity.is_none()
        && key.address.scene_instance_id != 0)
        .then(
            || nara_dev_protocol::session_rpc::MultiMeshInstanceAddress {
                session_epoch: key.session_epoch,
                scene_instance: key.address.scene_instance_id,
                entity_uuid: key.address.entity_uuid.clone(),
                instance_index: key.instance_index,
                instance_revision: key.instance_revision,
            },
        )
}

pub(crate) fn summarize(
    snapshot: &FrozenCaptureSnapshot,
    ids: &mut [u32],
    width: u32,
    remaining: &mut u64,
) -> Result<Vec<SomHitSummary>, CaptureError> {
    let mut stats = BTreeMap::new();
    // Resolve winning draw tokens to public stable IDs only after attributing
    // each pixel to its actual submitted source (including imported siblings).
    for (i, id) in ids.iter_mut().enumerate() {
        if *id == 0 {
            continue;
        }
        let d = &snapshot.draws[*id as usize - 1];
        *id = d.id;
        let (x, y) = (i as u32 % width, i as u32 / width);
        let (_, count, l, t, r, b) = stats
            .entry((d.id, d.kind as u8, d.name.as_deref()))
            .or_insert((d, 0u64, x, y, x, y));
        *count += 1;
        *l = x.min(*l);
        *t = y.min(*t);
        *r = x.max(*r);
        *b = y.max(*b);
    }
    let mut hits = Vec::with_capacity(stats.len());
    for (d, pixel_count, l, t, r, b) in stats.into_values() {
        if let Some(key) = &d.key {
            *remaining = remaining
                .checked_sub(hit_bytes(d))
                .ok_or(CaptureError::Invalid("diagnostic memory budget exceeded"))?;
            hits.push(SomHitSummary {
                som_id: d.id,
                key: key.clone(),
                kind: d.kind,
                name: d.name.clone(),
                pixel_count,
                coverage_pct: 100. * pixel_count as f32 / ids.len() as f32,
                screen_rect: [l, t, r - l + 1, b - t + 1],
            });
        }
    }
    Ok(hits)
}

#[cfg(all(test, feature = "3d"))]
#[test]
fn multimesh_hit_json_tracks_only_the_edited_scene_buffer() {
    use nara_core::{Vec3, Vec4};
    use nara_render_data_3d::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};
    use nara_scene::{EntityIdentity, SceneInstanceId, SceneMember, spatial::GlobalTransform};
    let mut world = nara_ecs::World::new();
    let uuid = "b77b1875-a263-4fd1-b493-c73b4c69104a";
    let records = MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default(); 4]).unwrap();
    let [a, b] = [1, 2].map(|id| {
        world
            .spawn((
                SceneMember(SceneInstanceId::from_raw(id)),
                EntityIdentity(uuid.parse().unwrap()),
                GlobalTransform::default(),
                MultiMesh3d::from_mesh(
                    nara_render_3d::geometry::cuboid(Vec3::ONE).unwrap(),
                    records.clone(),
                ),
            ))
            .id()
    });
    let clone = world
        .spawn((
            SceneMember(SceneInstanceId::from_raw(1)),
            EntityIdentity(uuid.parse().unwrap()),
            GlobalTransform::default(),
            MultiMesh3d::from_mesh(
                nara_render_3d::geometry::cuboid(Vec3::ONE).unwrap(),
                records.clone(),
            ),
        ))
        .id();
    let unmanaged = FrozenCaptureSnapshot::extract(&world, 7);
    assert_eq!(unmanaged.ids().len(), 12);
    assert!(unmanaged.ids().keys().all(|key| !key.identity_verified));
    // Supply the two verified addresses at the manager lookup boundary. The clone
    // has the same SceneMember, EntityIdentity and instance buffer as A.
    for changed in [false, true] {
        if changed {
            world
                .get_mut::<MultiMesh3d>(b)
                .unwrap()
                .instances
                .edit_batch(|batch| batch.update(3, |v| v.color = Vec4::X))
                .unwrap();
        }
        let snapshot = FrozenCaptureSnapshot::extract_with(&world, 7, |e| {
            [a, b].contains(&e).then(|| nara_scene::LiveEntityAddress {
                instance: world.get::<SceneMember>(e).unwrap().0,
                entity: uuid.parse().unwrap(),
            })
        });
        let mut pixels: Vec<_> = (1..=12).collect();
        let hits = summarize(&snapshot, &mut pixels, 4, &mut { u64::MAX }).unwrap();
        assert_eq!(hits.len(), 12);
        assert_eq!(snapshot.ids().len(), 12);
        for hit in hits.iter().filter(|h| !h.key.identity_verified) {
            assert_eq!(hit.key.diagnostic_entity, Some(clone.to_bits()));
            assert!(multi_mesh_instance_address(hit).is_none());
        }
        let managed: Vec<_> = hits.iter().filter(|h| h.key.identity_verified).collect();
        assert_eq!(managed.len(), 8);
        for (i, hit) in managed.into_iter().enumerate() {
            let row = serde_json::json!(hit);
            let key = &row["key"];
            assert_eq!(key["address"]["scene_instance_id"], 1 + i / 4);
            assert_eq!(key["address"]["entity_uuid"], uuid);
            assert_eq!(key["instance_index"], i % 4);
            let host = [a, b][i / 4];
            let revision = world.get::<MultiMesh3d>(host).unwrap().instances.revision();
            assert_eq!(
                serde_json::json!(multi_mesh_instance_address(hit).unwrap()),
                serde_json::json!({
                    "session_epoch": 7, "scene_instance": 1 + i / 4, "entity_uuid": uuid,
                    "instance_index": i % 4, "instance_revision": revision
                })
            );
            assert_eq!(
                key["instance_revision"].as_u64().unwrap() > records.revision(),
                changed && i >= 4
            );
        }
    }
}

#[test]
fn shared_image_is_charged_once_per_blend_phase() {
    use nara_asset::image::{ImageAsset, ImageExtent, ImageFormat, SamplerDescriptor};
    let mut surface = Surface {
        image: Some(std::sync::Arc::new(
            ImageAsset::new(
                ImageExtent::new(1, 1),
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                vec![255; 4],
            )
            .unwrap(),
        )),
        sampler: SamplerDescriptor::LINEAR_CLAMP,
        alpha: AlphaMode::Blend(BlendMode::Straight),
        cull: false,
        missing: false,
        max_alpha: 1.,
    };
    let mut keys = std::collections::HashSet::new();
    assert!(keys.insert(texture_key(&surface)));
    assert!(!keys.insert(texture_key(&surface)));
    surface.alpha = AlphaMode::Blend(BlendMode::Additive);
    assert!(keys.insert(texture_key(&surface)));
    assert_eq!(keys.len(), 2);
}
