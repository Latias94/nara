use std::time::Duration;

use nara::{
    app::App,
    input::{
        ButtonTransitionPhase, InputEdge, InputEdgeKind, InputPlugin, InputPointerId, InputSeatId,
        InputWindowId, MouseButton,
    },
    prelude::Vec2,
    ui::{
        UiPlugin, UiSize, UiSurfaceContentTransform, UiSurfaceEndpoint, UiSurfaceId, UiSurfaceSlot,
        install_ui_surface,
        kernel::{UiLocalKey, UiPoint},
        presentation::publish_presented_frame,
        ui_candidate_frame,
    },
};

use super::{DOMAIN, Page, Settings, View};

#[test]
fn title_sector_picker_has_room_for_both_arrows_and_selects_a_sector() {
    let mut app = App::new();
    app.add_plugins((InputPlugin, UiPlugin::default())).unwrap();
    let surface = UiSurfaceId::new(1).unwrap();
    let endpoint = UiSurfaceEndpoint::new(
        InputWindowId::PRIMARY,
        InputSeatId::PRIMARY,
        InputPointerId::PRIMARY,
    );
    let transform =
        UiSurfaceContentTransform::direct(UiSize::new(768.0, 480.0).unwrap(), 1.5).unwrap();
    let world = app.world_mut().unwrap();
    install_ui_surface(
        world,
        UiSurfaceSlot::new(surface, endpoint, transform).unwrap(),
    )
    .unwrap();
    let title = View::mount(world, Page::Title, &Settings::default(), true, 0, "").unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();

    let frame = ui_candidate_frame(app.world(), surface).unwrap().unwrap();
    let key = UiLocalKey::runtime(DOMAIN, "sector-picker").unwrap();
    let picker = frame
        .hit_regions()
        .iter()
        .find(|hit| hit.enabled() && hit.key().local_key() == Some(&key))
        .unwrap();
    let rect = picker.rect();
    assert_eq!(rect.size().height(), 38.0);

    let world = app.world_mut().unwrap();
    publish_presented_frame(world, &frame, 1).unwrap();
    for (fraction, expected) in [(0.9, 1), (0.1, 0)] {
        let point = UiPoint::new(
            rect.origin().x() + rect.size().width() * fraction,
            rect.origin().y() + rect.size().height() / 2.0,
        );
        assert_eq!(frame.hit_test(point).unwrap().key(), picker.key());
        let physical = transform.authored_to_physical(point).unwrap();
        let position = Vec2::new(physical.x(), physical.y()) / transform.platform_scale_factor();
        let world = app.world_mut().unwrap();
        for phase in [
            ButtonTransitionPhase::Pressed,
            ButtonTransitionPhase::Released,
        ] {
            world.write_message(InputEdge::new(
                InputWindowId::PRIMARY,
                InputSeatId::PRIMARY,
                InputEdgeKind::PointerButton {
                    pointer: InputPointerId::PRIMARY,
                    button: MouseButton::Left,
                    phase,
                    position: Some(position),
                },
            ));
        }
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(title.selected_sector(app.world()), expected);
    }
}
