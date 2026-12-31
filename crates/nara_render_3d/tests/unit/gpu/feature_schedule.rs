use super::*;
use crate::{FeatureDescriptor, FeatureTextureError, FeatureTextureRead, FeatureTextureWrite};
use nara_core::Mat4;
use nara_ecs::Entity;
use nara_render_core::{RenderTarget, RenderViewId, ViewMapping3d, ViewportRect};

const FIRST: GraphResourceKey = GraphResourceKey::new("test", "first");
const SECOND: GraphResourceKey = GraphResourceKey::new("test", "second");

struct Feature(FeatureDescriptor, Option<PooledTextureDescriptor>);

impl RenderFeature3d for Feature {
    fn descriptor(&self) -> FeatureDescriptor {
        self.0
    }

    fn texture_descriptor(
        &self,
        view: &ExtractedView,
        _: GraphResourceKey,
    ) -> Option<PooledTextureDescriptor> {
        self.1.or_else(|| {
            Some(PooledTextureDescriptor::target(
                view.viewport.extent(),
                wgpu::TextureFormat::Rgba16Float,
            ))
        })
    }
}

fn plan(descriptors: &[FeatureDescriptor]) -> Result<SharedPlan, WgpuRenderError> {
    let mut stages: [Vec<Box<dyn RenderFeature3d>>; 4] = Default::default();
    for &descriptor in descriptors {
        stages[descriptor.stage as usize].push(Box::new(Feature(descriptor, None)));
    }
    SharedPlan::new(stages.each_ref().map(Vec::as_slice), &view(), true)
}

fn view() -> ExtractedView {
    ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        Entity::PLACEHOLDER,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::PrimaryWindow,
        ViewportRect::new(3, 6, 16, 16).unwrap(),
        ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
        0,
        None,
    )
}

fn assert_error(descriptors: &[FeatureDescriptor], kind: ErrorKind) -> FeatureTextureError {
    let Err(WgpuRenderError::Pass(error)) = plan(descriptors) else {
        panic!("expected a feature texture error");
    };
    let error = error.downcast_ref::<FeatureTextureError>().unwrap();
    assert_eq!(error.kind, kind);
    *error
}

#[test]
fn feature_writes_cannot_alias_internal_attachments() {
    const WRITES: &[&[FeatureTextureWrite]] = &[
        &[FeatureTextureWrite {
            key: texture::NORMAL,
            hook: FeatureHook::Prepare,
        }],
        &[FeatureTextureWrite {
            key: texture::VELOCITY,
            hook: FeatureHook::Compute,
        }],
        &[FeatureTextureWrite {
            key: texture::DEPTH,
            hook: FeatureHook::Prepare,
        }],
        &[FeatureTextureWrite {
            key: texture::OIT_ACCUM,
            hook: FeatureHook::Prepare,
        }],
        &[FeatureTextureWrite {
            key: texture::OIT_REVEAL,
            hook: FeatureHook::Prepare,
        }],
        &[FeatureTextureWrite {
            key: texture::FEATURE_SCRATCH.indexed(3),
            hook: FeatureHook::Prepare,
        }],
    ];
    for &shared_writes in WRITES {
        let feature = FeatureDescriptor {
            shared_writes,
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        };
        let error = assert_error(&[feature], ErrorKind::ReservedAttachment);
        assert_eq!(error.key, shared_writes[0].key);
    }
}

#[test]
fn read_only_features_cannot_read_a_later_color_stage_or_hook() {
    let consumer = FeatureDescriptor {
        shared_reads: &[FeatureTextureRead {
            key: FIRST,
            hook: FeatureHook::Prepare,
            optional: true,
        }],
        ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
    };
    let mut producer = FeatureDescriptor {
        shared_writes: &[FeatureTextureWrite {
            key: FIRST,
            hook: FeatureHook::Prepare,
        }],
        ..FeatureDescriptor::new(RenderFeature3dStage::OpaqueComposite)
    };
    let error = assert_error(&[consumer, producer], ErrorKind::PrematureRead);
    assert_eq!(error.key, FIRST);
    assert_eq!(error.consumer.stage, RenderFeature3dStage::AfterOpaque);
    assert_eq!(
        error.producer.unwrap().stage,
        RenderFeature3dStage::OpaqueComposite
    );

    producer.stage = consumer.stage;
    let error = assert_error(&[consumer, producer], ErrorKind::PrematureRead);
    assert_eq!(error.consumer.hook, FeatureHook::Prepare);
    assert_eq!(error.producer.unwrap().index, 1);
    assert!(plan(&[producer, consumer]).is_ok());
}

#[test]
fn required_missing_producers_error_and_optional_inputs_fall_back() {
    let mut consumer = FeatureDescriptor {
        shared_reads: &[FeatureTextureRead {
            key: FIRST,
            hook: FeatureHook::Draw,
            optional: false,
        }],
        ..FeatureDescriptor::new(RenderFeature3dStage::AfterTransparent)
    };
    let error = assert_error(&[consumer], ErrorKind::MissingProducer);
    assert_eq!(error.consumer.hook, FeatureHook::Draw);
    assert!(error.producer.is_none());
    consumer.shared_reads = &[FeatureTextureRead {
        key: FIRST,
        hook: FeatureHook::Draw,
        optional: true,
    }];
    assert!(plan(&[consumer]).unwrap().reads.is_empty());
}

#[test]
fn compute_dependencies_reorder_producers_and_report_cycles() {
    let mut first = FeatureDescriptor {
        shared_reads: &[FeatureTextureRead {
            key: SECOND,
            hook: FeatureHook::Compute,
            optional: false,
        }],
        shared_writes: &[FeatureTextureWrite {
            key: FIRST,
            hook: FeatureHook::Compute,
        }],
        ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
    };
    let second = FeatureDescriptor {
        shared_reads: &[FeatureTextureRead {
            key: FIRST,
            hook: FeatureHook::Compute,
            optional: false,
        }],
        shared_writes: &[FeatureTextureWrite {
            key: SECOND,
            hook: FeatureHook::Compute,
        }],
        ..FeatureDescriptor::new(RenderFeature3dStage::AfterTransparent)
    };
    let error = assert_error(&[first, second], ErrorKind::Cycle);
    assert_eq!(error.consumer.hook, FeatureHook::Compute);
    assert_eq!(error.producer.unwrap().hook, FeatureHook::Compute);
    first.shared_reads = &[];
    assert_eq!(plan(&[second, first]).unwrap().order, [(0, 0), (3, 0)]);
}

#[test]
fn screen_lighting_outputs_validate_producer_and_descriptor() {
    use wgpu::{TextureDimension, TextureFormat, TextureUsages as Usage, TextureViewDimension};

    let view = view();
    let extent = nara_render_core::Extent2d::new(19, 22).unwrap();
    for (compute, prepare, format, usage) in [
        (
            &[FeatureTextureWrite {
                key: Render3dShared::CONTACT_SHADOWS,
                hook: FeatureHook::Compute,
            }][..],
            &[FeatureTextureWrite {
                key: Render3dShared::CONTACT_SHADOWS,
                hook: FeatureHook::Prepare,
            }][..],
            TextureFormat::R32Float,
            Usage::STORAGE_BINDING,
        ),
        (
            &[FeatureTextureWrite {
                key: Render3dShared::SCREEN_INDIRECT,
                hook: FeatureHook::Compute,
            }][..],
            &[FeatureTextureWrite {
                key: Render3dShared::SCREEN_INDIRECT,
                hook: FeatureHook::Prepare,
            }][..],
            TextureFormat::Rgba16Float,
            Usage::STORAGE_BINDING | Usage::TEXTURE_BINDING,
        ),
    ] {
        let make = |desc, writes| {
            let features: [Box<dyn RenderFeature3d>; 1] = [Box::new(Feature(
                FeatureDescriptor {
                    shared_writes: writes,
                    ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
                },
                Some(desc),
            ))];
            SharedPlan::new([&features, &[], &[], &[]], &view, false)
        };
        let valid = PooledTextureDescriptor {
            usage,
            ..PooledTextureDescriptor::target(extent, format)
        };
        assert!(make(valid, compute).is_ok());
        if compute[0].key == Render3dShared::SCREEN_INDIRECT {
            let srgb = PooledTextureDescriptor {
                format: TextureFormat::Rgba8UnormSrgb,
                ..valid
            };
            let Err(WgpuRenderError::Pass(error)) = make(srgb, compute) else {
                panic!("sRGB output cannot be a storage texture")
            };
            assert_eq!(
                error.downcast_ref::<FeatureTextureError>().unwrap().kind,
                ErrorKind::InvalidUsage
            );
            assert!(
                make(
                    PooledTextureDescriptor {
                        usage: Usage::TEXTURE_BINDING | Usage::RENDER_ATTACHMENT,
                        ..srgb
                    },
                    compute
                )
                .is_ok()
            );
        }
        let mut too_small = valid;
        too_small.size.height -= 1;
        let mut array = valid;
        array.size.depth_or_array_layers = 2;
        for (descriptor, writes, kind) in [
            (valid, prepare, ErrorKind::InvalidWriteHook),
            (
                PooledTextureDescriptor {
                    dimension: TextureDimension::D3,
                    ..valid
                },
                compute,
                ErrorKind::InvalidDimension,
            ),
            (
                PooledTextureDescriptor {
                    view_dimension: Some(TextureViewDimension::D2Array),
                    ..valid
                },
                compute,
                ErrorKind::InvalidDimension,
            ),
            (array, compute, ErrorKind::InvalidDimension),
            (
                PooledTextureDescriptor {
                    sample_count: 4,
                    ..valid
                },
                compute,
                ErrorKind::InvalidSampleCount,
            ),
            (
                PooledTextureDescriptor {
                    mip_level_count: 2,
                    ..valid
                },
                compute,
                ErrorKind::InvalidMipCount,
            ),
            (
                PooledTextureDescriptor {
                    format: TextureFormat::Rgba8Uint,
                    ..valid
                },
                compute,
                ErrorKind::InvalidFormat,
            ),
            (
                PooledTextureDescriptor {
                    usage: Usage::TEXTURE_BINDING,
                    ..valid
                },
                compute,
                ErrorKind::InvalidUsage,
            ),
            (too_small, compute, ErrorKind::InvalidExtent),
        ] {
            let Err(WgpuRenderError::Pass(error)) = make(descriptor, writes) else {
                panic!("expected {kind:?}")
            };
            let error = error.downcast_ref::<FeatureTextureError>().unwrap();
            assert_eq!(error.key, compute[0].key);
            assert_eq!(error.kind, kind);
        }
    }
}

#[test]
fn compute_only_rejects_raster_flags_even_without_shadow_cascades() {
    for flag in [
        FeatureFlags::DEPTH_PREPASS,
        FeatureFlags::CAST_SHADOWS,
        FeatureFlags::CAST_LOCAL_SHADOWS,
        FeatureFlags::WRITE_SURFACE_NORMALS,
        FeatureFlags::WRITE_SURFACE_VELOCITY,
        FeatureFlags::WRITE_REACTIVE_MASK,
        FeatureFlags::SCENE_COLOR,
        FeatureFlags::OPAQUE_DEPTH,
        FeatureFlags::SCENE_LIGHTING,
        FeatureFlags::DIRECTIONAL_COOKIES,
        FeatureFlags::LATE_DRAW,
    ] {
        let descriptor = FeatureDescriptor {
            flags: FeatureFlags::COMPUTE_ONLY | flag,
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        };
        let features: [Box<dyn RenderFeature3d>; 1] = [Box::new(Feature(descriptor, None))];
        let Err(WgpuRenderError::Pass(error)) =
            SharedPlan::new([&features, &[], &[], &[]], &view(), false)
        else {
            panic!("accepted COMPUTE_ONLY with {flag:?}");
        };
        assert_eq!(
            error
                .downcast_ref::<crate::ComputeOnlyFeatureError>()
                .unwrap()
                .flags,
            flag
        );
    }
}

#[test]
fn shadow_prepare_can_read_but_cannot_produce_transient_textures() {
    let mut descriptor = FeatureDescriptor {
        flags: FeatureFlags::CAST_SHADOWS,
        shared_writes: &[FeatureTextureWrite {
            key: FIRST,
            hook: FeatureHook::ShadowPrepare,
        }],
        ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
    };
    let error = assert_error(&[descriptor], ErrorKind::InvalidWriteHook);
    assert_eq!(error.key, FIRST);
    assert_eq!(error.consumer.hook, FeatureHook::ShadowPrepare);
    descriptor.shared_writes = &[];
    descriptor.shared_reads = &[FeatureTextureRead {
        key: FIRST,
        hook: FeatureHook::ShadowPrepare,
        optional: true,
    }];
    assert!(plan(&[descriptor]).is_ok());
}

#[test]
fn transparent_hook_reads_and_stock_transparent_steps_resolve_consistently() {
    let producer = FeatureDescriptor {
        shared_writes: &[FeatureTextureWrite {
            key: FIRST,
            hook: FeatureHook::Compute,
        }],
        ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
    };
    let consumer = FeatureDescriptor {
        shared_reads: &[FeatureTextureRead {
            key: FIRST,
            hook: FeatureHook::Transparent,
            optional: false,
        }],
        ..FeatureDescriptor::new(RenderFeature3dStage::AfterTransparent)
    };
    let shared_plan = plan(&[producer, consumer]).expect("transparent shared read plans cleanly");
    assert!(shared_plan.reads.contains(&(TRANSPARENT, FIRST)));
    assert!(shared_plan.stock_reads(TRANSPARENT_Z_WRITE, crate::AtmosphereLut::TEXTURE));
    assert!(shared_plan.stock_reads(TRANSPARENT_PRE_OIT, crate::AtmosphereLut::TEXTURE));
    assert!(shared_plan.stock_reads(TRANSPARENT, crate::AtmosphereLut::TEXTURE));
}

#[test]
fn reactive_only_skips_feature_normals_and_velocity() {
    let plan = plan(&[FeatureDescriptor {
        flags: FeatureFlags::WRITE_REACTIVE_MASK,
        ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
    }])
    .unwrap();
    let passes: Vec<_> = super::super::surface_passes(plan.surface_writes, [true; 3])
        .map(|(id, _)| id)
        .collect();
    assert_eq!(
        passes,
        [nara_render_core::graph::PassId(
            crate::Render3dShared::REACTIVE_MASK_LABEL
        )]
    );
}
