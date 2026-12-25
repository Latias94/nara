use nara_reflect::{ComponentValue, Schema};
use nara_render_data::RenderLayers;
use nara_render_data_3d::{
    ReflectionCapture3d, ReflectionCaptureError, ReflectionCaptureMode,
    builtin_render_data_3d_schemas,
};

#[test]
fn capture_settings_round_trip_without_the_runtime_refresh_revision() {
    let schema = ReflectionCapture3d::type_schema().unwrap();
    assert!(builtin_render_data_3d_schemas().unwrap().contains(&schema));
    let mut settings = ReflectionCapture3d::new(ReflectionCaptureMode::OnDemand);
    assert_eq!(settings.refresh_revision(), 1);
    settings.resolution = 64;
    settings.capture_layers = RenderLayers::layer(7);
    let authored = settings.encode_component().unwrap();
    settings.refresh();
    assert!(settings.refresh_revision() > 1);
    assert_eq!(settings.encode_component().unwrap(), authored);
    let decoded = ReflectionCapture3d::decode_component((&authored).into()).unwrap();
    assert_eq!(decoded.mode, settings.mode);
    assert_eq!(decoded.resolution, 64);
    assert_eq!(decoded.capture_layers, RenderLayers::layer(7));
    assert_eq!(decoded.refresh_revision(), 1);
}

#[test]
fn refresh_tokens_are_unique_across_replaced_components() {
    let mut first = ReflectionCapture3d::new(ReflectionCaptureMode::OnDemand);
    let mut replacement = ReflectionCapture3d::new(ReflectionCaptureMode::OnDemand);
    first.refresh();
    replacement.refresh();
    assert!(replacement.refresh_revision() > first.refresh_revision());
}

#[test]
fn capture_validation_rejects_invalid_faces_resolution_and_clip_planes() {
    let mut settings =
        ReflectionCapture3d::new(ReflectionCaptureMode::RealtimeAmortized { faces_per_frame: 0 });
    assert_eq!(settings.validate(), Err(ReflectionCaptureError::FaceBudget));
    settings.mode = ReflectionCaptureMode::OnDemand;
    settings.resolution = 48;
    assert_eq!(settings.validate(), Err(ReflectionCaptureError::Resolution));
    settings.resolution = 64;
    settings.far = settings.near;
    assert_eq!(settings.validate(), Err(ReflectionCaptureError::ClipPlanes));

    let sparse = ComponentValue::map([("resolution", ComponentValue::U64(48))]);
    assert!(ReflectionCapture3d::decode_component((&sparse).into()).is_err());
}
