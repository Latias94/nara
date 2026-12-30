use nara_app::{App, CoreStage, FixedTime};
use nara_core::Vec2;
use nara_ecs::{IntoScheduleConfigs, Res, ResMut};
use nara_input::*;
#[test]
fn deferred_four_finger_exclusive_ownership() {
    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    let seat = InputSeatId::PRIMARY;
    let window = InputWindowId::PRIMARY;
    install(&mut app, window, 25.);
    app.add_systems(
        CoreStage::First,
        (|mut frame: ResMut<InputFrame>| frame.defer_touch_routing()).in_set(InputSet::RouteUi),
    )
    .unwrap()
    .add_systems(
        CoreStage::First,
        (|mut frame: ResMut<InputFrame>,
          mut controls: ResMut<VirtualControls>,
          maps: Res<ActionMaps>| {
            for i in 0..frame.edges().len() {
                let Some(key) = TouchKey::from_edge(&frame.edges()[i]) else {
                    continue;
                };
                let id = key.id;
                let screen = (id == 1).then_some(UiRouteToken(10));
                if controls.after_screen(&mut frame, i, &maps, screen) {
                    assert!(id >= 3);
                    controls.after_world(&mut frame, i, (id == 3).then_some(UiRouteToken(20)));
                }
                assert_eq!(
                    frame.touch_owner(i),
                    Some(
                        [
                            TouchOwner::ScreenUi(UiRouteToken(10)),
                            TouchOwner::VirtualControl(VirtualControlId(5)),
                            TouchOwner::WorldUi(UiRouteToken(20)),
                            TouchOwner::GameplayGesture(GestureOwnerId(4))
                        ][id as usize - 1]
                    )
                );
                assert_eq!(frame.is_consumed(i), id != 4);
            }
        })
        .in_set(InputSet::RouteWorldUi),
    )
    .unwrap();
    for phase in [TouchPhase::Started, TouchPhase::Moved, TouchPhase::Ended] {
        for id in 1..=4 {
            app.world_mut()
                .unwrap()
                .write_message(InputEdge::new(
                    window,
                    seat,
                    InputEdgeKind::Touch {
                        id,
                        phase,
                        position: Vec2::splat(if phase == TouchPhase::Started {
                            id as f32 * 10.
                        } else {
                            5.
                        }),
                        force: None,
                    },
                ))
                .unwrap();
        }
        app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert_eq!(
            app.world().resource::<ActionState>().pressed("fire"),
            phase != TouchPhase::Ended
        );
    }
    for id in 1..=4 {
        assert_eq!(
            app.world()
                .resource::<VirtualControls>()
                .owner(TouchKey { window, seat, id }),
            None
        );
    }
}

fn install(app: &mut App, window: InputWindowId, size: f32) {
    let seat = InputSeatId::PRIMARY;
    let maps = ActionMaps::new(
        ActionMapBuilder::gameplay()
            .bind_key("fire", KeyCode::Space)
            .unwrap()
            .build()
            .unwrap(),
    );
    let mut controls = VirtualControls::default();
    let region = TouchRegion {
        min: Vec2::ZERO,
        max: Vec2::splat(size),
    };
    controls
        .install(
            VirtualControlLayout {
                window,
                seat,
                geometry_revision: 1,
                usable: region,
                controls: vec![VirtualControl {
                    id: VirtualControlId(5),
                    region,
                    action: ActionId::new("fire").unwrap(),
                    context: ActionContext::gameplay(),
                    kind: VirtualControlKind::Button(Default::default()),
                }],
            },
            &maps,
            &mut ActionState::default(),
        )
        .unwrap();
    app.insert_resource(maps)
        .unwrap()
        .insert_resource(controls)
        .unwrap();
}
#[cfg(feature = "wgpu")]
#[test]
fn navigation_before_four_contacts_routes_through_presented_documents() {
    use crate::{
        Ui, UiDocument, UiFrameWork, UiPlugin, UiPresentation, UiSurfaceMode, WorldUiPresentation,
    };
    use fret_core::layout::ViewportMetrics;
    use nara_app::{FrameIntent, RuntimeInstance};
    use nara_asset::AssetPlugin;
    use nara_core::{Mat4, Vec3};
    use nara_render_core::{
        Color, Extent2d, ExtractedView, ExtractedViews, RenderTarget, RenderViewId, ViewLoadOp,
        ViewMapping3d, ViewportRect, WorldInputMapping2d,
        build_render_frame_packet_with_world_canvas,
        runtime_integration::publish_presented_world_frame,
    };
    use nara_window::{Window, WindowResolution};
    for exact in [false, true] {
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
        let w = InputWindowId::new(window.id.get());
        install(&mut app, w, 50.);
        let world = app.world_mut().unwrap();
        world.spawn(window.clone());
        let view = ExtractedView {
            view_layers: nara_core::RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: world.spawn_empty().id(),
            target: RenderTarget::PrimaryWindow,
            viewport: ViewportRect::new(0, 0, 100, 100).unwrap(),
            mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        };
        let mut views = ExtractedViews::default();
        views.push(view);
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
        let mut mount = |name: &str, mode: UiSurfaceMode| {
            let mut doc =
                UiDocument::from_fretb(include_bytes!("../fixtures/simple.fretb"), name).unwrap();
            let metrics = ViewportMetrics::new([100., 100.]);
            if let Some((surface, _)) = mode.world_surface() {
                doc.prepare_surface(metrics, surface, 0.).unwrap();
            } else {
                doc.prepare(metrics, 1., 0.).unwrap();
            }
            let revision = doc.layout_revision();
            let mut ui = world.non_send_mut::<Ui>();
            let id = ui.mount(doc, mode);
            let mut surfaces = ui.surfaces.borrow_mut();
            let s = surfaces.get_mut(&id).unwrap();
            s.screen_receipt = Some(crate::surface::ScreenReceipt::fixture(
                1,
                s.binding_generation,
                s.document.settled_layout_revision(),
            ));
            s.presented = Some(UiPresentation {
                window: window.id,
                frame_index: 1,
                work: UiFrameWork::default(),
            });
            if mode.world_surface().is_some() {
                s.publish_world_view(
                    RenderTarget::Window(window.id),
                    frame.presentation_stamp(),
                    WorldUiPresentation {
                        painter_depth: 0.2,
                        layout_revision: revision,
                        mode,
                        work: UiFrameWork::default(),
                        view,
                    },
                    None,
                );
            }
            UiRouteToken(id.raw())
        };
        let screen = mount(
            "SmallPanelButton",
            UiSurfaceMode::ScreenOverlay {
                target: RenderTarget::PrimaryWindow,
            },
        );
        let panel = mount(
            "PanelButton",
            UiSurfaceMode::WorldSpace3d {
                transform: Mat4::from_translation(Vec3::new(0., 0., 0.8)),
                size_meters: Vec2::splat(1.),
                resolution: Extent2d::new(100, 100).unwrap(),
                double_sided: false,
                depth_test: true,
            },
        );
        let verify = move |f: Res<InputFrame>| {
            let owners = [
                TouchOwner::ScreenUi(screen),
                TouchOwner::VirtualControl(VirtualControlId(5)),
                TouchOwner::WorldUi(panel),
                TouchOwner::GameplayGesture(GestureOwnerId(4)),
            ];
            for (i, owner) in owners.iter().enumerate() {
                assert_eq!(f.touch_owner(i + 1), Some(*owner));
                assert_eq!(f.is_consumed(i + 1), i != 3);
            }
        };
        app.add_systems(CoreStage::First, verify.in_set(InputSet::PickWorld))
            .unwrap()
            .add_systems(FrameIntent, verify.in_set(InputSet::PickWorld))
            .unwrap();
        for phase in [TouchPhase::Started, TouchPhase::Moved, TouchPhase::Ended] {
            let world = app.world_mut().unwrap();
            let mut send = |kind| {
                world
                    .write_message(InputEdge::new(w, InputSeatId::PRIMARY, kind))
                    .unwrap();
            };
            send(InputEdgeKind::Key {
                key: KeyCode::KeyZ,
                phase: if phase == TouchPhase::Moved {
                    ButtonTransitionPhase::Released
                } else {
                    ButtonTransitionPhase::Pressed
                },
            });
            for (index, x) in [10., 45., 55., 95.].into_iter().enumerate() {
                send(InputEdgeKind::Touch {
                    id: index as u64 + 1,
                    phase,
                    position: Vec2::splat(if phase == TouchPhase::Started { x } else { 15. }),
                    force: None,
                });
            }
            if exact {
                app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            } else {
                app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
            }
            assert_eq!(
                app.world().resource::<ActionState>().pressed("fire"),
                phase != TouchPhase::Ended
            );
        }
    }
}
