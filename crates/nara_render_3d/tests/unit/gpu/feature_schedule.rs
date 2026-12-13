use super::*;
use crate::{FeatureDescriptor, FeatureTextureError, FeatureTextureRead, FeatureTextureWrite};
use nara_core::Mat4;
use nara_ecs::Entity;
use nara_render_core::{RenderTarget, RenderViewId, ViewMapping3d, ViewportRect};

const FIRST: GraphResourceKey = GraphResourceKey::new("test", "first");
const SECOND: GraphResourceKey = GraphResourceKey::new("test", "second");

struct Feature(FeatureDescriptor);

impl RenderFeature3d for Feature {
    fn descriptor(&self) -> FeatureDescriptor {
        self.0
    }

    fn texture_descriptor(
        &self,
        view: &ExtractedView,
        _: GraphResourceKey,
    ) -> Option<PooledTextureDescriptor> {
        Some(PooledTextureDescriptor::target(
            view.viewport.extent(),
            wgpu::TextureFormat::Rgba16Float,
        ))
    }
}

fn plan(descriptors: &[FeatureDescriptor]) -> Result<SharedPlan, WgpuRenderError> {
    let mut stages: [Vec<Box<dyn RenderFeature3d>>; 4] = Default::default();
    for &descriptor in descriptors {
        stages[descriptor.stage as usize].push(Box::new(Feature(descriptor)));
    }
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        Entity::PLACEHOLDER,
        RenderTarget::PrimaryWindow,
        ViewportRect::new(0, 0, 16, 16).unwrap(),
        ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
        0,
        None,
    );
    SharedPlan::new(stages.each_ref().map(Vec::as_slice), &view, true)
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
