use nara_asset::BlendMode;
use nara_render_core::{ViewLoadOp, gpu::RenderViewPass};

use super::*;
use crate::TransparencyMode;

include!("../../common/oit.rs");

#[test]
fn extraction_routes_only_stock_source_over_layers_to_oit() {
    let mut world = scene_world();
    layer(&mut world, true);
    layer(&mut world, false);
    glass(&mut world);
    spawn_quad(
        &mut world,
        Vec2::ONE,
        Vec3::NEG_Z * 3.0,
        unlit(Color::WHITE, AlphaMode::Blend(BlendMode::Additive)),
    );
    let packet = frame(&mut world, MsaaSamples::Off);
    let mut pass = Gpu3dPass::default();
    for (mode, expected) in [
        (None, 0),
        (Some(TransparencyMode::WeightedBlendedOit), 2),
        (Some(TransparencyMode::Sorted), 0),
    ] {
        if let Some(mode) = mode {
            world.insert_resource(mode);
        }
        pass.begin_frame(&world, &[&packet]);
        pass.extract(&world, &packet, &|_, _| false);
        let batches = pass
            .target_captures
            .active()
            .draws
            .view(packet.views()[0].id)
            .unwrap();
        assert_eq!(batches.oit().len(), expected);
        assert_eq!(
            batches.transmission_opaque().len() + batches.sorted_transparent().len(),
            4 - expected
        );
        assert!(batches.stock_transmission);
        assert!(batches.transmission_writes_depth());
        if expected > 0 {
            let order: Vec<_> = batches
                .oit()
                .iter()
                .map(|batch| {
                    let draw = &pass.scene.instances.draws[batch.draw];
                    pass.scene
                        .instances
                        .materials
                        .get(draw.material)
                        .alpha
                        .blend()
                })
                .collect();
            assert_eq!(
                order,
                [Some(BlendMode::Straight), Some(BlendMode::Premultiplied)]
            );
        }
        pass.finish_frame_extraction(false);
    }
}
