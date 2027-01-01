use nara_ecs::World;
use nara_render_3d::{FeatureFlags, Gpu3dPass, RenderFeature3d, RenderFeature3dStage};
use nara_render_core::{
    Extent2d, RenderFramePacket, RenderTarget, ViewportRect,
    gpu::{RenderViewPass, WgpuRenderError},
};

include!("../common/feature_frame.rs");

#[test]
fn prepare_extracts_ecs_state_for_both_feature_stages() {
    use std::sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    };

    use nara_ecs::Resource;
    #[derive(Resource)]
    struct CounterResource(u32);

    struct ExtractingFeature {
        stage: RenderFeature3dStage,
        flags: FeatureFlags,
        observed: Arc<AtomicU32>,
        multiplier: u32,
    }

    impl RenderFeature3d for ExtractingFeature {
        fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
            nara_render_3d::FeatureDescriptor {
                flags: self.flags,
                ..nara_render_3d::FeatureDescriptor::new(self.stage)
            }
        }

        fn extract(&mut self, world: &World, _: &[&RenderFramePacket]) {
            if let Some(counter) = world.get_resource::<CounterResource>() {
                self.observed
                    .store(counter.0 * self.multiplier, Ordering::SeqCst);
            }
        }

        fn draw(
            &mut self,
            _pass: &mut wgpu::RenderPass<'_>,
            _board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    let after_opaque = Arc::new(AtomicU32::new(0));
    let after_transparent = Arc::new(AtomicU32::new(0));

    let mut pass = Gpu3dPass::default();
    pass.register_feature(ExtractingFeature {
        stage: RenderFeature3dStage::AfterOpaque,
        flags: FeatureFlags::empty(),
        observed: Arc::clone(&after_opaque),
        multiplier: 3,
    });
    pass.register_feature(ExtractingFeature {
        stage: RenderFeature3dStage::AfterTransparent,
        flags: FeatureFlags::LATE_DRAW,
        observed: Arc::clone(&after_transparent),
        multiplier: 7,
    });
    pass.register_feature(ExtractingFeature {
        stage: RenderFeature3dStage::AfterTransparent,
        flags: FeatureFlags::empty(),
        observed: Arc::clone(&after_transparent),
        multiplier: 5,
    });

    let mut world = World::new();
    world.insert_resource(CounterResource(6));
    let frame = feature_frame(&mut world);
    pass.begin_frame(&world, &[&frame]);
    pass.extract(&world, &frame, &|_, _| false);
    assert_eq!(after_opaque.load(Ordering::SeqCst), 18);
    assert_eq!(after_transparent.load(Ordering::SeqCst), 42);
}

#[test]
fn pre_visibility_settles_once_on_present_discard_and_abort() {
    use nara_render_core::gpu::RenderPresentationHook;
    use std::sync::{Arc, Mutex};
    #[derive(Debug, PartialEq)]
    enum Event {
        Begin,
        Extract,
        Finish(bool),
        Target(bool),
        Retire,
    }
    struct Producer(Arc<Mutex<Vec<Event>>>);
    impl RenderFeature3d for Producer {
        fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
            nara_render_3d::FeatureDescriptor::new(RenderFeature3dStage::PreVisibility)
        }
        fn begin_frame_extraction(&mut self, _: &World, _: &[&RenderFramePacket], _: bool) {
            self.0.lock().unwrap().push(Event::Begin);
        }
        fn extract(&mut self, _: &World, _: &[&RenderFramePacket]) {
            self.0.lock().unwrap().push(Event::Extract);
        }
        fn finish_frame_extraction(&mut self, submitted: bool) {
            self.0.lock().unwrap().push(Event::Finish(submitted));
        }
        fn finish_target(&mut self, _: &RenderFramePacket, submitted: bool) {
            self.0.lock().unwrap().push(Event::Target(submitted));
        }
        fn retire_targets(
            &mut self,
            _: &dyn Fn(RenderTarget, nara_render_core::RenderPresentationStamp) -> bool,
        ) {
            self.0.lock().unwrap().push(Event::Retire);
        }
    }
    let mut world = World::new();
    let frame = feature_frame(&mut world);
    let mut pass = Gpu3dPass::default();
    let events = Arc::new(Mutex::new(Vec::new()));
    pass.register_feature(Producer(events.clone()));
    for (present, submitted) in [(true, true), (false, true), (false, false)] {
        pass.begin_frame_extraction(&world, &[&frame], true);
        pass.begin_frame(&world, &[&frame]);
        if present {
            pass.finish_frame_extraction(true);
            pass.on_image_submitted(&world, &frame);
            pass.on_presented(&mut world, &frame).unwrap();
        } else {
            pass.finish_unpresented_target(&frame, submitted);
            if !submitted {
                pass.abort_frame();
            }
            pass.finish_frame_extraction(submitted);
        }
        let RenderTarget::Image(image) = frame.target().logical_id() else {
            unreachable!()
        };
        pass.on_image_invalidated(&world, image, None);
        let mut expected = vec![
            Event::Begin,
            Event::Extract,
            Event::Finish(submitted),
            Event::Target(submitted),
            Event::Retire,
        ];
        if !present {
            expected.swap(2, 3);
        }
        assert_eq!(std::mem::take(&mut *events.lock().unwrap()), expected);
    }
    pass.begin_frame_extraction(&world, &[&frame], true);
    pass.finish_frame_extraction(false);
    assert_eq!(
        *events.lock().unwrap(),
        [Event::Begin, Event::Finish(false)]
    );
}
