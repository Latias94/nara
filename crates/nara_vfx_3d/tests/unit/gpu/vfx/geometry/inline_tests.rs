use std::mem::offset_of;

use crate::shader::builtin::VFX;
use nara_core::{Color, Mat4};
use nara_ecs::Entity;
use nara_render_core::{RenderTarget, RenderViewId, ViewLoadOp, ViewportRect};

use crate::vfx::{FULL_UV_RECT, VfxBlendMode, VfxStyle};
use nara_render_3d::CameraProjection;

use super::*;

#[test]
fn rolled_camera_keeps_screen_axes_and_world_up_for_cylindrical_quads() {
    let rotation = Mat4::from_rotation_z(std::f32::consts::FRAC_PI_2);
    let view = view(rotation);
    let mapping = view.mapping_3d().unwrap();
    let to_world = mapping.clip_to_world_matrix();
    let facing = Facing {
        camera: Camera::new(mapping).unwrap(),
        origin: Vec3::ZERO,
        sort_near: Vec3::ZERO,
        right: to_world.x_axis.truncate().normalize(),
        up: to_world.y_axis.truncate().normalize(),
    };
    let center = Vec3::new(1.0, 0.0, -3.0);
    let axes = facing.quad_axes(center, Vec2::splat(2.0), &QuadFacing::Screen);
    assert!(axes.0.abs_diff_eq(Vec3::Y, 1e-6));
    assert!(axes.1.abs_diff_eq(Vec3::NEG_X, 1e-6));

    let axes = facing.quad_axes(center, Vec2::splat(2.0), &QuadFacing::YAxis);
    assert_eq!(axes.1, Vec3::Y);
    assert!(axes.0.dot(center).abs() < 1e-6);
    let axes = facing.quad_axes(
        center,
        Vec2::splat(2.0),
        &QuadFacing::Velocity {
            velocity: Vec3::new(2.0, 0.0, 80.0),
            stretch_seconds: 1.0,
        },
    );
    assert!(axes.1.abs_diff_eq(Vec3::X * 2.0, 1e-6));
}

#[test]
fn perspective_view_culls_by_layer_and_frustum_then_sorts_visible_instances() {
    let quad = |z, style| VfxItem {
        bounds: None,
        geometry: VfxGeometry::Quad {
            center: [0.0, 0.0, z],
            size: Vec2::ONE,
            color: [1.0; 4],
            facing: QuadFacing::Screen,
        },
        soft_depth: 0.0,
        style,
        capture_index: 0,
        uv_rect: FULL_UV_RECT,
    };
    let mut scene = VfxScene::default();
    scene.items = vec![
        quad(-2.0, 0),
        quad(1.0, 0),
        quad(-5.0, 0),
        quad(-2.0, 0),
        quad(-4.0, 1),
    ];
    scene.styles = [RenderLayers::DEFAULT, RenderLayers::layer(1)]
        .into_iter()
        .map(|layers| VfxStyle {
            lit: false,
            reactive: false,
            entity: nara_ecs::Entity::PLACEHOLDER,
            mesh: None,
            image: None,
            layers,
            blend: VfxBlendMode::Alpha,
        })
        .collect();
    let mut prepared = ViewInstances::default();
    let view = view(Mat4::IDENTITY);
    prepared
        .prepare(
            &scene,
            (
                &view,
                &RenderLayers::DEFAULT.into(),
                nara_render_3d::ViewJitter3d::default(),
            ),
            ViewFog::default(),
        )
        .unwrap();
    let ordered = prepared
        .items
        .iter()
        .map(|item| item.original_index)
        .collect::<Vec<_>>();
    assert_eq!(ordered, [2, 0, 3]);
    prepared
        .prepare(
            &scene,
            (
                &view,
                &RenderLayers::layer(1).into(),
                nara_render_3d::ViewJitter3d::default(),
            ),
            ViewFog::default(),
        )
        .unwrap();
    assert_eq!(prepared.items.len(), 1);
    assert_eq!(prepared.items[0].original_index, 4);
}

#[test]
fn offscreen_billboards_do_not_consume_the_visible_trail_budget() {
    use crate::{Billboard3d, Trail3d, Vfx3dSimulationPlugin, vfx::VfxQueries};
    use nara_scene::spatial::{GlobalTransform, SpatialPlugin, Transform};

    let mut app = nara_app::App::new();
    app.add_plugins((
        nara_asset::AssetPlugin,
        SpatialPlugin,
        Vfx3dSimulationPlugin,
    ))
    .unwrap();
    let trail = app.world_mut().unwrap().spawn(Trail3d::default()).id();
    for x in [-0.5, 0.5] {
        app.world_mut()
            .unwrap()
            .entity_mut(trail)
            .insert(Transform::from_xyz(x, 0.0, -3.0));
        app.update_with_delta(std::time::Duration::from_millis(16))
            .unwrap();
    }
    let behind = GlobalTransform::from_transform(Transform::from_xyz(0.0, 0.0, 3.0));
    let world = app.world_mut().unwrap();
    world.spawn_batch((0..=MAX_VFX_INSTANCES_PER_FRAME).map(|_| (Billboard3d::default(), behind)));
    let mut scene = VfxScene::default();
    scene.capture_with_queries(world, RenderLayers::DEFAULT, &mut VfxQueries::default());
    let mut prepared = ViewInstances::default();
    let view = view(Mat4::IDENTITY);
    let visibility = RenderLayers::DEFAULT.into();
    prepared
        .prepare(
            &scene,
            (&view, &visibility, ViewJitter3d::default()),
            ViewFog::default(),
        )
        .unwrap();
    assert_eq!(
        (prepared.culled, prepared.dropped),
        (MAX_VFX_INSTANCES_PER_FRAME, 0)
    );
    assert_eq!(prepared.items.len(), 1);
    assert_eq!(scene.styles[prepared.items[0].style].entity, trail);

    // The same candidates still share one hard limit when all face the camera.
    for item in &mut scene.items {
        if let VfxGeometry::Quad { center, .. } = &mut item.geometry {
            center[2] = -3.0;
        }
    }
    prepared
        .prepare(
            &scene,
            (&view, &visibility, ViewJitter3d::default()),
            ViewFog::default(),
        )
        .unwrap();
    assert_eq!(prepared.items.len(), MAX_VFX_INSTANCES_PER_FRAME);
    assert_eq!((prepared.culled, prepared.dropped), (0, 1));
}

#[test]
fn fog_camera_matches_the_vfx_view_uniform_in_both_sample_modes() {
    let offsets = [
        offset_of!(ViewUniform, relative_to_clip),
        offset_of!(ViewUniform, clip_to_relative),
        offset_of!(ViewUniform, viewport),
        offset_of!(ViewUniform, depth_axis),
        offset_of!(ViewUniform, fog_camera),
        offset_of!(ViewUniform, atmosphere),
    ];
    let module = naga::front::wgsl::parse_str(VFX()).unwrap();
    let info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::MULTISAMPLED_SHADING,
    )
    .validate(&module)
    .unwrap();
    for (name, msaa) in [("fs_vfx", false), ("fs_vfx_msaa", true)] {
        let index = module
            .entry_points
            .iter()
            .position(|ep| ep.name == name)
            .unwrap();
        let usage = info.get_entry_point(index);
        let mut depths = module.global_variables.iter().filter_map(|(handle, var)| {
            if usage[handle].is_empty() {
                return None;
            }
            match module.types[var.ty].inner {
                naga::TypeInner::Image {
                    class: naga::ImageClass::Depth { multi },
                    ..
                } => Some(multi),
                _ => None,
            }
        });
        assert_eq!(depths.next(), Some(msaa));
        assert_eq!(depths.next(), None);
    }
    let (_, uniform) = module
        .global_variables
        .iter()
        .find(|(_, var)| {
            matches!(module.types[var.ty].inner,naga::TypeInner::Struct{span,..} if span as usize==size_of::<ViewUniform>()) && var.binding
                == Some(naga::ResourceBinding {
                    group: 0,
                    binding: 0,
                })
        })
        .unwrap();
    let naga::TypeInner::Struct { members, span } = &module.types[uniform.ty].inner else {
        panic!("VFX view binding must be a struct");
    };
    assert_eq!(*span as usize, size_of::<ViewUniform>());
    assert!(
        members
            .iter()
            .map(|member| member.offset as usize)
            .eq(offsets)
    );
}

fn view(matrix: Mat4) -> ExtractedView {
    let viewport = ViewportRect::new(0, 0, 32, 32).unwrap();
    ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target: RenderTarget::PrimaryWindow,
        viewport,
        mapping: CameraProjection::default()
            .view_mapping(matrix, viewport)
            .unwrap()
            .into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    }
}
