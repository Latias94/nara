use std::time::Duration;

use fret_core::layout::ViewportMetrics;
use fret_data::parse_blueprint;
use nara_app::{App, RuntimeInstance};
use nara_asset::AssetPlugin;
use nara_core::{Mat4, Ray3d, Vec3};
use nara_ecs::bevy_ecs::message::Messages;
use nara_input::{InputEdge, InputPlugin, InputWindowId, MouseButton};
use nara_render_core::{
    Color, Extent2d, ExtractedView, ExtractedViews, RenderTarget, ViewLoadOp, ViewMapping3d,
    ViewportRect, WorldInputMapping2d, build_render_frame_packet_with_world_canvas,
    runtime_integration::publish_presented_world_frame,
};
use nara_window::WindowResolution;

use crate::{UiActionEvent, UiFrameWork, UiPlugin, UiPresentation, surface::WorldUiPresentation};

use super::*;

struct Fixture {
    app: App,
    camera: nara_ecs::Entity,
    view: RenderViewId,
    window: Window,
}

impl Fixture {
    fn new() -> Self {
        let runtime = RuntimeInstance::start(App::new()).unwrap();
        let generation = runtime.generation();
        runtime.finish().unwrap();
        let mut app = App::new();
        app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
            .unwrap();
        let window = Window {
            resolution: WindowResolution::new(100, 100),
            focused: true,
            ..Default::default()
        };
        let world = app.world_mut().unwrap();
        world.spawn(window.clone());
        let camera = world.spawn_empty().id();
        let view = RenderViewId::try_acquire().unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            id: view,
            camera_entity: camera,
            target: RenderTarget::PrimaryWindow,
            viewport: ViewportRect::new(0, 0, 100, 100).unwrap(),
            mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        let frame = build_render_frame_packet_with_world_canvas(
            generation,
            1,
            Some(window.id),
            [&window],
            &views,
            None,
        )
        .unwrap()
        .unwrap();
        publish_presented_world_frame(world, &frame, Some(WorldInputMapping2d::identity()));
        Self {
            app,
            camera,
            view,
            window,
        }
    }

    fn mount(&mut self, name: &str, mode: UiSurfaceMode, view: RenderViewId) -> UiId {
        let source = format!(
            "template Hud {{ button width=100 height=100 label=\"Gate\" on-click=\"{name}\"; }}"
        );
        let mut document = UiDocument::new(parse_blueprint(&source).unwrap(), "Hud").unwrap();
        document
            .prepare(ViewportMetrics::new((100.0, 100.0)), 1.0, 0.0)
            .unwrap();
        let revision = document.prepared_revision();
        let mut ui = self.app.world_mut().unwrap().non_send_mut::<Ui>();
        let ui_id = ui.mount(document, mode);
        let mut surfaces = ui.surfaces.borrow_mut();
        let surface = surfaces.get_mut(&ui_id).unwrap();
        surface.presented = Some(UiPresentation {
            window: self.window.id,
            frame_index: 1,
            work: UiFrameWork::default(),
        });
        if matches!(mode, UiSurfaceMode::WorldSpace3d { .. }) {
            surface.world_presented.insert(
                self.window.id,
                WorldUiPresentation {
                    frame_index: 1,
                    layout_revision: revision,
                    mode,
                    views: vec![view],
                },
            );
        }
        ui_id
    }

    fn click(&mut self, exact: bool) -> Vec<String> {
        let center = Vec2::splat(50.0);
        let edges = [
            ButtonTransitionPhase::Pressed,
            ButtonTransitionPhase::Released,
        ]
        .map(|phase| {
            InputEdge::new(
                InputWindowId::new(self.window.id.get()),
                InputSeatId::PRIMARY,
                InputEdgeKind::PointerButton {
                    pointer: InputPointerId::PRIMARY,
                    button: MouseButton::Left,
                    phase,
                    position: Some(center),
                },
            )
        });
        self.app
            .world_mut()
            .unwrap()
            .resource_mut::<Messages<InputEdge>>()
            .write_batch(edges);
        if exact {
            self.app.step_fixed(Duration::from_millis(16)).unwrap();
        } else {
            self.app
                .update_with_delta(Duration::from_millis(16))
                .unwrap();
        }
        self.app
            .world_mut()
            .unwrap()
            .resource_mut::<Messages<UiActionEvent>>()
            .drain()
            .filter_map(|event| event.name)
            .collect()
    }
}

fn panel(depth: f32, depth_test: bool) -> UiSurfaceMode {
    UiSurfaceMode::WorldSpace3d {
        transform: Mat4::from_translation(Vec3::Z * depth),
        size_meters: Vec2::splat(2.0),
        resolution: Extent2d::new(100, 100).unwrap(),
        double_sided: false,
        depth_test,
    }
}

#[test]
fn screen_then_nearest_presented_world_panel_claim_the_edge_in_both_schedules() {
    let mut fixture = Fixture::new();
    let near = fixture.mount("near", panel(0.8, true), fixture.view);
    fixture.mount("far", panel(0.3, true), fixture.view);
    fixture.mount("other-viewport", panel(0.9, true), fixture.view.subview(1));
    let screen = fixture.mount(
        "screen",
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
        fixture.view,
    );
    assert_eq!(fixture.click(false), ["screen"]);
    let mut ui = fixture.app.world_mut().unwrap().non_send_mut::<Ui>();
    ui.unmount(screen);
    let moved = UiSurfaceMode::WorldSpace3d {
        transform: Mat4::from_translation(Vec3::X * 50.0),
        size_meters: Vec2::splat(2.0),
        resolution: Extent2d::new(100, 100).unwrap(),
        double_sided: false,
        depth_test: true,
    };
    ui.set_surface(near, moved);
    assert_eq!(fixture.click(true), ["near"]);
}

#[test]
fn a_cached_scene_hit_blocks_only_panels_using_depth() {
    let mut fixture = Fixture::new();
    fixture.mount("hidden", panel(0.8, true), fixture.view);
    let overlay = fixture.mount("through", panel(0.3, false), fixture.view);
    let ray = PresentedRay3d {
        window: fixture.window.id,
        camera: fixture.camera,
        view: fixture.view,
        frame_index: 1,
        ray: Ray3d::new(Vec3::Z, Vec3::NEG_Z).unwrap(),
        far_distance: Some(1.0),
    };
    let hit = WorldRayHit3d {
        entity: fixture.camera,
        point: Vec3::Z * 0.9,
        normal: Vec3::Z,
        distance: 0.1,
    };
    let mut queries = WorldPointerHits3d::default();
    queries.begin_batch(2);
    queries.set(0, ray, Some(hit));
    queries.set(1, ray, Some(hit));
    fixture.app.world_mut().unwrap().insert_resource(queries);
    assert_eq!(fixture.click(false), ["through"]);
    fixture
        .app
        .world_mut()
        .unwrap()
        .non_send_mut::<Ui>()
        .unmount(overlay);
    assert!(fixture.click(true).is_empty());
}
