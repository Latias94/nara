#![cfg(all(feature = "2d", feature = "3d"))]
#[path = "support/game.rs"]
mod game;
use nara_asset::{
    Assets,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
};
use nara_core::{Affine3A, Color, Vec2, Vec3};
use nara_dev_capture::*;
use nara_ecs::World;
use nara_render_2d::prelude::{
    Mesh2d, Mesh2dAsset, Mesh2dVertex, RenderLayers, Sprite, TileCell, TileCoord, TileIndex,
    Tilemap,
};
use nara_render_core::gpu::{GpuContext, Renderer};
use nara_scene::{
    EntityIdentity,
    spatial::{GlobalRenderOrder2d, GlobalTransform, RenderOrder2d, Visibility},
};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};
const SIDE: u32 = 256;
fn gpu() -> GpuContext {
    nara_render_host::OffscreenRunner::request_gpu(Some(wgpu::Backends::VULKAN), None).unwrap()
}
fn uuid(i: u32) -> String {
    format!("00000000-0000-4000-8000-{i:012}")
}
fn identity(i: u32) -> EntityIdentity {
    EntityIdentity(uuid(i).parse().unwrap())
}
fn pos(x: f32, y: f32, z: f32) -> GlobalTransform {
    GlobalTransform::from_affine(Affine3A::from_translation(Vec3::new(x, y, z)))
}
fn hole() -> ImageAsset {
    let mut bytes = Vec::new();
    for y in 0..16 {
        for x in 0..16 {
            let a = if (5..11).contains(&x) && (5..11).contains(&y) {
                0
            } else {
                255
            };
            bytes.extend([250, 112, 35, a]);
        }
    }
    ImageAsset::new(
        ImageExtent::new(16, 16),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        bytes,
    )
    .unwrap()
}
fn camera(name: &str) -> DiagnosticCameraSpec {
    DiagnosticCameraSpec {
        name: name.into(),
        width: SIDE,
        height: SIDE,
        projection: DiagnosticProjection::Orthographic3d {
            half_height: 4.,
            near: 0.1,
            far: 20.,
        },
        position: [0., 0., 8.],
        target: [0.; 3],
        up: [0., 1., 0.],
        layer_mask: Some(1),
    }
}
fn save(bundle: &CaptureBundle, file: &str) {
    let sheet = bundle.contact_sheet.as_ref().unwrap();
    assert_eq!(sheet.manifest.tiles.len(), 4 * bundle.views.len());
    if let Some(dir) = std::env::var_os("NARA_DEV_CAPTURE_VISUAL_DIR").map(PathBuf::from) {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(file), &sheet.png).unwrap();
    }
}
fn at(x: f32, y: f32) -> usize {
    ((4. - y) * 32.) as usize * SIDE as usize + ((4. + x) * 32.) as usize
}
fn hit(view: &CapturedView, i: u32) -> u32 {
    view.hits
        .iter()
        .find(|h| h.key.address.entity_uuid == uuid(i))
        .unwrap()
        .som_id
}
#[test]
#[ignore = "requires native Vulkan"]
fn multi_camera_3d_cutout_skinned_multimesh_non_polluting_and_order_invariant() {
    let gpu = gpu();
    let mut game = game::Game::new(gpu.clone());
    let mut control = game::Game::new(gpu);
    let first = game.frame(1);
    assert!(first == control.frame(1));
    let snapshot = FrozenCaptureSnapshot::extract(&game.world, 100);
    let a = camera("Front");
    let mut b = camera("Right");
    b.position = [4., 1., 8.];
    let mut c = camera("Perspective");
    c.position = [-2., 2., 8.];
    c.projection = DiagnosticProjection::Perspective3d {
        near: 0.1,
        far: 20.,
        fov_y_degrees: 55.,
    };
    let mut plan = CapturePlan::all(vec![a, b, c]);
    let cancel = AtomicBool::new(false);
    let bundle =
        capture_diagnostic_views(&game.world, &mut game.renderer, &snapshot, &plan, &cancel)
            .unwrap();
    save(&bundle, "contact_sheet_3d.png");
    let view = &bundle.views[0];
    let ids = &view.entity_ids;
    assert_eq!(ids[at(0., 0.)], 0);
    assert_eq!(ids[at(0.8, 0.)], hit(view, 2));
    assert_eq!(ids[at(-2., 1.6)], hit(view, 1));
    assert_eq!(ids[at(2., 1.6)], hit(view, 3));
    assert_eq!(ids[at(3.5, 0.)], 0);
    assert!(view.depth[at(2., 1.6)] < 1.);
    assert_eq!(view.depth[at(0., 0.)], 1.);
    assert_eq!(view.rgba[&CaptureAovKind::Color][at(0., 0.) * 4 + 3], 0);
    assert!(view.rgba[&CaptureAovKind::Color][at(2., 1.6) * 4 + 1] > 240);
    assert_eq!(view.rgba[&CaptureAovKind::Normal][at(0.8, 0.) * 4 + 2], 255);
    assert_eq!(
        view.hits
            .iter()
            .filter(|h| h.kind == SomDrawKind::MultiMesh3d)
            .map(|h| h.key.instance_index)
            .collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    assert_eq!(
        view.coverage,
        SomCoverageStats {
            complete: true,
            submitted_draws: 4,
            submitted_instances: 6,
            covered_draws: 4,
            covered_instances: 6,
            covered_cutout_3d: 1,
            covered_skinned_3d: 1,
            covered_multimesh_3d: 3,
            ..Default::default()
        }
    );
    plan.cameras.rotate_right(1);
    let rotated =
        capture_diagnostic_views(&game.world, &mut game.renderer, &snapshot, &plan, &cancel)
            .unwrap();
    for (i, original) in bundle.views.iter().enumerate() {
        let other = &rotated.views[(i + 1) % 3];
        assert_eq!(
            blake3::hash(&original.rgba[&CaptureAovKind::Color]),
            blake3::hash(&other.rgba[&CaptureAovKind::Color])
        );
        assert_eq!(
            blake3::hash(bytemuck::cast_slice(&original.entity_ids)),
            blake3::hash(bytemuck::cast_slice(&other.entity_ids))
        );
        assert!(
            original == other,
            "AOVs or hit summaries diverged for {}",
            original.camera.name
        );
    }
    let mut calls = 0;
    let aborted = capture_with_progress(
        &game.world,
        &mut game.renderer,
        &snapshot,
        &plan,
        &cancel,
        |_| {
            calls += 1;
            cancel.store(true, Ordering::Release)
        },
    );
    assert!(matches!(aborted, Err(CaptureError::Cancelled)));
    assert_eq!(calls, 1);
    let actual = game.frame(2);
    assert!(actual != first, "frame 2 must contain the moved cube");
    let expected = control.frame(2);
    assert_eq!(blake3::hash(&actual), blake3::hash(&expected));
    assert!(actual == expected);
}
#[test]
#[ignore = "requires native Vulkan"]
fn capture_2d_sprites_cutout_and_why_invisible() {
    let mut world = World::new();
    let solid = |c| Sprite::from_color(Vec2::splat(2.), c);
    world.spawn((
        identity(1),
        solid(Color::BLUE),
        pos(-2., 1., 0.),
        RenderOrder2d::default(),
        GlobalRenderOrder2d {
            layer: 2,
            ..Default::default()
        },
    ));
    world.spawn((
        identity(2),
        solid(Color::RED),
        pos(-2., 1., 0.),
        RenderOrder2d::default(),
        GlobalRenderOrder2d {
            layer: 1,
            ..Default::default()
        },
    ));
    world.spawn((
        identity(3),
        Sprite::from_image(hole(), Vec2::splat(2.)),
        pos(1.5, 1., 0.),
    ));
    world.spawn((identity(4), solid(Color::WHITE), pos(12., 0., 0.)));
    world.spawn((
        identity(5),
        solid(Color::WHITE),
        pos(0., 0., 0.),
        Visibility::Hidden,
    ));
    world.spawn((
        identity(6),
        solid(Color::WHITE),
        pos(0., 0., 0.),
        RenderLayers::layer(2),
    ));
    let mut assets = Assets::<Mesh2dAsset>::default();
    let vertices = [Vec2::new(-1., -0.8), Vec2::new(1., -0.8), Vec2::Y]
        .map(|position| Mesh2dVertex {
            position,
            uv: Vec2::ZERO,
            color: [0., 1., 0.5, 1.],
        })
        .to_vec();
    let mesh = Mesh2d::from_geometry(
        &mut assets,
        Mesh2dAsset::new(vertices, vec![0, 1, 2]).unwrap(),
    )
    .unwrap();
    world.insert_resource(assets);
    world.spawn((identity(7), mesh, pos(0., -2., 0.)));
    world.spawn((
        identity(8),
        Tilemap::new(Vec2::ONE).with_cell(
            TileCoord::new(2, -3),
            TileCell::new(TileIndex(0)).with_color(Color::YELLOW),
        ),
        pos(0., 0., 0.),
    ));
    world.spawn((
        solid(Color::MAGENTA).with_size(Vec2::splat(0.5)),
        pos(-2.5, -2.5, 0.),
    ));
    // Only the bottom-right quadrant of the selected atlas region is clear.
    // Mirroring both axes moves the hole to the upper left of an anchored quad.
    let mut atlas = Sprite::from_image(hole(), Vec2::splat(1.5)).with_flip(true, true);
    atlas.anchor = nara_render_2d::prelude::SpriteAnchor::TOP_LEFT;
    atlas.texture_region = Some(nara_render_2d::prelude::TextureRegion::new(
        Vec2::ZERO,
        Vec2::splat(0.5),
    ));
    world.spawn((identity(9), atlas, pos(-0.75, 3.75, 0.)));
    let snapshot = FrozenCaptureSnapshot::extract(&world, 101);
    let mut cam = camera("Flat");
    cam.projection = DiagnosticProjection::Flat2d {
        center: [0.; 2],
        half_extents: [4.; 2],
    };
    let bundle = capture_diagnostic_views(
        &world,
        &mut Renderer::new(gpu()),
        &snapshot,
        &CapturePlan::all(vec![cam]),
        &AtomicBool::new(false),
    )
    .unwrap();
    save(&bundle, "contact_sheet_2d.png");
    let v = &bundle.views[0];
    let ids = &v.entity_ids;
    assert_eq!(ids[at(-2., 1.)], hit(v, 1));
    assert_eq!(ids[at(1.5, 1.)], 0);
    assert_eq!(ids[at(2.3, 1.)], hit(v, 3));
    assert_eq!(ids[at(0., -2.)], hit(v, 7));
    assert_eq!(ids[at(2.5, -2.5)], hit(v, 8));
    assert_eq!(ids[at(-2.5, -2.5)], 0);
    assert_eq!(v.coverage.unmapped_draws, 1);
    assert_eq!(ids[at(-0.55, 3.55)], 0);
    assert_eq!(ids[at(0.55, 3.55)], hit(v, 9));
    assert_eq!(ids[at(-0.55, 2.45)], hit(v, 9));
    assert_eq!(v.coverage.submitted_draws, 7);
    assert_eq!(v.coverage.covered_2d, 6);
    let mut renderer = Renderer::new(gpu());
    for aov in [
        CaptureAovKind::Color,
        CaptureAovKind::Normal,
        CaptureAovKind::EntityId,
        CaptureAovKind::Depth,
    ] {
        let plan = CapturePlan {
            cameras: vec![v.camera.clone()],
            aovs: [aov].into_iter().collect(),
            contact_sheet_columns: None,
        };
        let single = capture_diagnostic_views(
            &world,
            &mut renderer,
            &snapshot,
            &plan,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(single.views[0].rgba.len(), 1);
        assert_eq!(single.views[0].rgba[&aov], v.rgba[&aov]);
    }
    let reports = diagnose_why_invisible(
        &snapshot,
        &v.camera,
        Some(ids),
        Some(&v.depth),
        Some(&v.rgba[&CaptureAovKind::Color]),
        &(1..=6).map(uuid).collect::<Vec<_>>(),
    );
    use WhyInvisibleReason::*;
    for (r, reason) in reports.iter().zip([
        Visible,
        DrawOrderOverlay,
        Visible,
        OutsideFrustum,
        HiddenVisibility,
        LayerMismatch,
    ]) {
        assert_eq!(r.reasons, [reason]);
    }
}

#[cfg(feature = "ui")]
#[test]
#[ignore = "requires native Vulkan"]
fn preview_resolves_imports_and_inspects_the_presented_frame() {
    use std::{fs, path::Path};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("ui")).unwrap();
    fs::write(
        root.join("ui/panel.fret"),
        "@fret(1)\nexport component Panel() {\n    frame(w: 48px, h: 36px, bg: #51e2c5)\n}\n",
    )
    .unwrap();
    let path = Path::new("ui/hud.fret");
    fs::write(root.join(path), "@fret(1)\nimport \"./panel.fret\" as child\nexport component Hud() {\n    child::Panel()\n}\n").unwrap();
    let options = UiPreviewOptions {
        width: 80,
        height: 60,
        scale_factor: 1.5,
        max_nodes: 0,
        backend: Some(wgpu::Backends::VULKAN),
    };
    let output = render_fret_ui_preview(path, Some(root), &options).unwrap();
    assert_eq!((output.physical_width, output.physical_height), (120, 90));
    assert_eq!(output.png[16..20], 120u32.to_be_bytes());
    assert_eq!(output.png[20..24], 90u32.to_be_bytes());
    let surface = &output.inspect.surfaces[0];
    assert!(surface.presented_frame.is_some() && !surface.stale_geometry);
    assert_eq!(
        (
            surface.logical_width,
            surface.logical_height,
            surface.scale_factor
        ),
        (80., 60., 1.5)
    );
    assert!(
        output.inspect.truncated
            && output.inspect.nodes.is_empty()
            && output.inspect.total_nodes > 0
    );
}

#[path = "support/parity.rs"]
mod parity;
