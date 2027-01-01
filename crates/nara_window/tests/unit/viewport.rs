use crate::*;

fn metrics(w: u32, h: u32) -> WindowViewportMetrics {
    WindowViewportMetrics::from_resolution(WindowResolution::new(w, h), 1).unwrap()
}

fn region(m: WindowViewportMetrics) -> UsableInteractionRegion {
    m.usable_region(Default::default())
}

fn bottom(m: WindowViewportMetrics) -> f64 {
    region(m).largest_rect().unwrap().max[1]
}

#[test]
fn desktop_retina_and_invalid_metrics() {
    let desktop = metrics(1920, 1080);
    assert_eq!(region(desktop).regions(), &[desktop.screen_rect()]);
    let mut retina = metrics(2400, 1800).resolution;
    retina.scale_factor = 2.;
    retina.safe_area_insets.top = 96.;
    let m = WindowViewportMetrics::from_resolution(retina, 7).unwrap();
    assert_eq!(
        region(m).bounds(),
        WindowLogicalRect {
            min: [0., 48.],
            max: [1200., 900.]
        }
    );
    retina.safe_area_insets.bottom = 2000.;
    assert!(
        region(WindowViewportMetrics::from_resolution(retina, 8).unwrap())
            .regions()
            .is_empty()
    );
    assert!(region(metrics(0, 0)).regions().is_empty());
    for scale in [0., -1., f64::NAN, f64::INFINITY] {
        retina.scale_factor = scale;
        assert_eq!(
            WindowViewportMetrics::from_resolution(retina, 1),
            Err(ViewportMetricsError::InvalidScale)
        );
    }
    assert!(WindowLogicalRect::new([1., 0.], [0., 2.]).is_err());
}

#[test]
fn bottom_keyboard_and_resized_viewports_do_not_double_subtract() {
    let mut m = metrics(400, 800);
    m.keyboard_mode = KeyboardOcclusionMode::Overlay;
    m.ime_occlusion = Some(WindowLogicalRect {
        min: [0., 500.],
        max: [400., 800.],
    });
    assert_eq!(bottom(m), 500.);
    m.visible_rect.max[1] = 500.;
    assert_eq!(bottom(m), 500.);
    m.resolution.physical_height = 500;
    m.keyboard_mode = KeyboardOcclusionMode::Resized;
    m.ime_occlusion = Some(WindowLogicalRect {
        min: [0., 200.],
        max: [400., 500.],
    });
    assert_eq!(bottom(m), 500.);
    m.resolution.safe_area_insets.bottom = 20.;
    assert_eq!(bottom(m), 480.);
}

#[test]
fn floating_keyboard_and_half_open_edges() {
    let mut m = metrics(400, 800);
    m.keyboard_mode = KeyboardOcclusionMode::Overlay;
    m.ime_occlusion = Some(WindowLogicalRect {
        min: [100., 300.],
        max: [300., 500.],
    });
    let r = region(m);
    assert_eq!(r.regions().len(), 4);
    assert_eq!(r.regions().iter().map(|a| a.area()).sum::<f64>(), 280_000.);
    assert!(!r.contains([100., 300.]));
    assert!(r.contains([300., 300.]));
    assert!(!r.contains([400., 300.]));
    assert_eq!(r.largest_rect(), Some(r.regions()[0]));
    assert_eq!(r.rect_for_anchor([200., 400.]), r.largest_rect());
    assert_eq!(r.rect_for_anchor([200., 500.]), Some(r.regions()[1]));
}

#[test]
fn canonical_strips_conserve_area_and_never_overlap() {
    let mut m = metrics(400, 800);
    m.visible_rect.min = [12., 17.];
    m.resolution.safe_area_insets.bottom = 20.;
    let base = region(m).bounds();
    let edges = [-10., 0., 12., 17., 200., 400., 780., 800., 900.];
    for x in edges {
        for y in edges {
            for right in edges {
                for bottom in edges {
                    let Ok(rect) = WindowLogicalRect::new([x, y], [right, bottom]) else {
                        continue;
                    };
                    m.ime_occlusion = Some(rect);
                    m.keyboard_mode = KeyboardOcclusionMode::Overlay;
                    let r = region(m);
                    assert_eq!(
                        r.regions().iter().map(|a| a.area()).sum::<f64>()
                            + base.intersect(rect).area(),
                        base.area()
                    );
                    for (i, a) in r.regions().iter().enumerate() {
                        assert!(!a.is_empty());
                        assert!(a.intersect(rect).is_empty());
                        assert!(r.regions()[..i].iter().all(|b| a.intersect(*b).is_empty()));
                    }
                    m.keyboard_mode = KeyboardOcclusionMode::Resized;
                    assert_eq!(region(m).regions(), &[base]);
                }
            }
        }
    }
}
#[cfg(feature = "runtime")]
#[test]
fn duplicate_metrics_preserve_revision() {
    let mut registry = WindowViewportRegistry::default();
    let id = crate::WindowId::new(1);
    let mut m = metrics(400, 800);
    assert_eq!(registry.publish(id, m), Ok(1));
    m.geometry_revision = 42;
    assert_eq!(registry.publish(id, m), Ok(1));
    m.visible_rect.max[1] = 500.;
    assert_eq!(registry.publish(id, m), Ok(2));
}

#[cfg(feature = "runtime")]
#[test]
fn viewport_only_invalidates_presentation_but_preserves_surface_identity() {
    let id = WindowId::PRIMARY;
    let handles = backend::BackendWindowHandles::default();
    let mut m = metrics(400, 800);
    handles
        .insert_with_resolution(id, crate::runtime::tests::provider(), m.resolution)
        .unwrap();
    let (_source, lease) = handles.acquire_surface(id).unwrap().into_parts();
    let before = lease.ready().unwrap();
    let stamp = WindowPresentationStamp {
        surface: before.stamp,
        gpu_epoch: std::num::NonZeroU64::MIN,
        frame_index: 1,
        presentation_sequence: 1,
        external_texture_revision: None,
    };
    let signal = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    assert!(lease.publish_presented(stamp, &signal));
    m.geometry_revision = u64::MAX;
    m.visible_rect.max[1] = 500.;
    assert!(handles.update_viewport(id, m).unwrap());
    assert!(!handles.update_viewport(id, m).unwrap());
    let after = lease.ready().unwrap();
    assert_eq!(before.resolution, after.resolution);
    assert_eq!(after.stamp.binding, before.stamp.binding);
    assert_eq!(after.stamp.geometry.get(), before.stamp.geometry.get() + 1);
    assert_eq!(handles.current_presentation(id), None);
    assert!(!lease.publish_presented(stamp, &signal));
    m.resolution.safe_area_insets.top = 10.;
    assert!(handles.update_geometry(id, m.resolution).unwrap());
    let current = handles.viewport_metrics(id).unwrap();
    assert_eq!(current.visible_rect.max[1], 500.);
    assert_eq!(current.geometry_revision, after.stamp.geometry.get() + 1);
}
#[cfg(feature = "runtime")]
#[test]
fn logical_host_owns_revision_and_keyboard_mode() {
    let mut app = nara_app::App::new();
    app.add_plugin(WindowPlugin::default()).unwrap();
    let id = WindowId::PRIMARY;
    let mut m = metrics(400, 500).with_keyboard(
        KeyboardOcclusionMode::Resized,
        Some(WindowLogicalRect::new([0., 200.], [400., 500.]).unwrap()),
    );
    m.resolution.safe_area_insets.bottom = 20.;
    let world = app.world_mut().unwrap();
    assert!(set_window_viewport(world, id, m).unwrap());
    m.geometry_revision = 99;
    assert!(!set_window_viewport(world, id, m).unwrap());
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let published = *app
        .world()
        .resource::<WindowViewportRegistry>()
        .get(id)
        .unwrap();
    assert_eq!(published.geometry_revision, 1);
    assert_eq!(bottom(published), 480.);
}
