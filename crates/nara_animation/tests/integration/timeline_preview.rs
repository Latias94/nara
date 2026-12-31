use nara_animation::{KeyframeValue, timeline::*};

fn door() -> TimelineAsset {
    let signal = |time_secs, name: &str| SignalMarker {
        time_secs,
        name: name.into(),
        payload: Some("door".into()),
    };
    let key = |time_secs, v| TimelineKeyframe {
        time_secs,
        value: KeyframeValue::F32(v),
        interpolation: TimelineInterpolation::Linear,
    };
    let cue = |bus: &str, volume| AudioCueMarker {
        time_secs: 0.5,
        clip: "87ff874b-ee5c-4757-929b-fd069e1c62bf".parse().unwrap(),
        bus: bus.into(),
        volume,
        pitch: 1.0,
        target: TimelineTarget::SelfEntity,
    };
    TimelineAsset::new(
        2.0,
        vec![
            TimelineTrack::Signal {
                name: "door".into(),
                markers: vec![
                    signal(0.0, "ready"),
                    signal(0.5, "unlock"),
                    signal(0.5, "shake"),
                ],
            },
            TimelineTrack::CameraCut {
                markers: vec![CameraCutMarker {
                    time_secs: 0.5,
                    camera: TimelineTarget::Named("closeup".into()),
                    blend_secs: 0.1,
                }],
            },
            TimelineTrack::Activation {
                target: TimelineTarget::Named("sparks".into()),
                intervals: vec![ActivationInterval {
                    start_secs: 0.5,
                    end_secs: 1.0,
                }],
                restore_on_stop: true,
            },
            TimelineTrack::Property {
                target: TimelineTarget::Named("lamp".into()),
                component_type: "nara.PointLight".into(),
                field_path: "intensity".into(),
                keyframes: vec![key(0.0, 0.0), key(0.5, 8.0), key(1.0, 0.0)],
            },
            TimelineTrack::Property {
                target: TimelineTarget::Named("door".into()),
                component_type: "nara.StandardMaterial".into(),
                field_path: "roughness".into(),
                keyframes: vec![key(0.0, 1.0), key(1.0, 0.0)],
            },
            TimelineTrack::AudioCue {
                markers: vec![cue("fx", 0.5), cue("fx", 0.75), cue("music", 0.25)],
            },
        ],
    )
    .unwrap()
}

fn silent(frame: TimelinePreviewFrame) {
    assert!(
        frame.signals.is_empty()
            && frame.audio_markers.is_empty()
            && frame.audition_queue.is_empty()
    );
}

#[test]
fn fractional_steps_dispatch_at_the_displayed_cut_time_once() {
    let signal = |time_secs| TimelineTrack::Signal {
        name: "fx".into(),
        markers: vec![SignalMarker {
            time_secs,
            name: "spark".into(),
            payload: None,
        }],
    };
    let asset = TimelineAsset::new(0.3, vec![signal(0.3), signal(0.25)]).unwrap();
    let mut s = SharedTimelinePreviewSession::new(asset);
    s.play();
    silent(s.tick(0.1));
    silent(s.tick(0.1));
    let frame = s.tick(0.1);
    assert_eq!(frame.time_secs, 0.3);
    assert_eq!(
        frame
            .signals
            .iter()
            .map(|(_, m)| m.time_secs)
            .collect::<Vec<_>>(),
        [0.25, 0.3]
    );
    assert!(!s.is_playing());
    silent(s.seek(0.3));
    silent(s.step_fixed(0.1));
}

#[test]
fn door_transport_resamples_without_duplicate_dispatch() {
    let source = door();
    let mut s = SharedTimelinePreviewSession::new(source.clone());
    silent(s.tick(0.5));
    s.play();
    assert_eq!(s.tick(0.25).signals[0].1.name, "ready");
    s.pause();
    silent(s.tick(0.5));
    let burst = s.step_fixed(0.25);
    assert!(!s.is_playing());
    assert_eq!(
        burst
            .signals
            .iter()
            .map(|(_, m)| m.name.as_str())
            .collect::<Vec<_>>(),
        ["unlock", "shake"]
    );
    assert_eq!(burst.audition_queue.len(), 3);
    assert_eq!(
        burst.camera.as_ref().unwrap().camera,
        TimelineTarget::Named("closeup".into())
    );
    assert_eq!(
        burst.safe_frame,
        CameraSafeFrame {
            aspect: 16.0 / 9.0,
            action_safe: 0.9,
            title_safe: 0.8
        }
    );
    assert_eq!(burst.properties[0].value, KeyframeValue::F32(8.0));
    assert_eq!(burst.properties[1].value, KeyframeValue::F32(0.5));
    assert_eq!(
        burst.active_vfx[0].target,
        TimelineTarget::Named("sparks".into())
    );
    assert_eq!(burst.active_vfx[0].age_secs, 0.0);
    s.play();
    s.set_window_focused(false);
    assert!(!s.is_playing());
    silent(s.step_fixed(1.0));
    silent(s.tick(1.0));
    assert_eq!(s.time_secs(), 0.5);
    s.set_window_focused(true);
    assert!(s.is_playing());
    silent(s.seek(0.5));
    let fading = s.tick(0.25);
    assert_eq!(fading.active_vfx[0].age_secs, 0.25);
    assert_eq!(fading.properties[0].value, KeyframeValue::F32(4.0));
    silent(fading.clone());
    assert!(s.seek(1.0).active_vfx.is_empty());
    assert_eq!(s.seek(0.75), fading);
    let rewind = s.seek(0.25);
    assert!(rewind.camera.is_none() && rewind.active_vfx.is_empty());
    silent(rewind);
    assert_eq!(s.seek(0.5), burst);
    silent(s.seek(2.5));
    assert!(!s.is_playing());
    s.restart();
    assert_eq!(s.tick(0.25).signals.len(), 1);
    assert_eq!(s.tick(0.25), burst);
    assert_eq!(s.tick(0.25), fading);
    assert_eq!(source, door());
}

#[test]
fn mute_keeps_telemetry_without_deferred_audition_and_diagnostics_are_tier_local() {
    let mut s = SharedTimelinePreviewSession::new(door());
    s.audio_muted = true;
    let f = s.seek(0.5);
    assert_eq!(f.audio_markers.len(), 3);
    assert_eq!(f.bus_levels["fx"], 0.75);
    assert_eq!(f.bus_levels["music"], 0.25);
    assert!(f.audition_queue.is_empty());
    s.audio_muted = false;
    silent(s.step_fixed(0.25));
    s.restart();
    assert_eq!(s.tick(0.5).audition_queue, f.audio_markers);
    use MaterialQualityTier::*;
    for tier in [Low, Medium, High, Ultra] {
        s.record_material_pass(tier, "color", Ok(()));
        s.record_material_pass(tier, "shadow", Err("missing binding".into()));
    }
    s.record_material_pass(High, "shadow", Ok(()));
    assert!(s.diagnostics[&High].available_channels.contains("shadow"));
    assert!(s.diagnostics[&High].errors.is_empty());
    assert_eq!(s.diagnostics[&Low].errors["shadow"], "missing binding");
    assert!(!s.diagnostics[&Low].available_channels.contains("shadow"));
}

#[test]
fn dense_ntml_preview_preflights_records_and_payloads_without_advancing() {
    let track = |count: usize, payload: usize| TimelineTrack::Signal {
        name: "x".repeat(16384),
        markers: (0..count)
            .map(|i| SignalMarker {
                time_secs: if i < 2 { 0.0 } else { 1.0 },
                name: "m".into(),
                payload: (payload > 0).then(|| "y".repeat(payload)),
            })
            .collect(),
    };
    let asset = TimelineAsset::new(1.0, (0..4).map(|_| track(16384, 0)).collect()).unwrap();
    #[cfg(feature = "cooked")]
    assert!(asset.encode_cooked().unwrap().len() < MAX_TIMELINE_COOKED_BYTES);
    let mut preview = SharedTimelinePreviewSession::new(asset);
    preview.play();
    assert_eq!(
        preview.try_seek(1.0),
        Err(TimelinePreviewError::RecordLimit)
    );
    assert_eq!(preview.time_secs(), 0.0);
    assert!(preview.is_playing());
    let retry = preview.try_seek(0.5).unwrap();
    assert_eq!(retry.signals.len(), 8);
    assert!(std::sync::Arc::ptr_eq(
        &retry.signals[0].0,
        &retry.signals[1].0
    ));
    let mut heavy = SharedTimelinePreviewSession::new(
        TimelineAsset::new(1.0, vec![track(512, 16384)]).unwrap(),
    );
    assert_eq!(
        heavy.step_fixed(1.0).error,
        Some(TimelinePreviewError::ByteLimit)
    );
    assert_eq!(heavy.time_secs(), 0.0);
    let mut session = SharedTimelinePreviewSession::new(door());
    let frame = session.seek(0.5);
    assert!(std::sync::Arc::ptr_eq(
        &frame.audio_markers,
        &frame.audition_queue
    ));
}

#[test]
fn material_alias_checks_canonical_path_size() {
    for n in 1021..=1025 {
        let track = TimelineTrack::Property {
            target: TimelineTarget::SelfEntity,
            component_type: "nara.MaterialParameterOverrides".into(),
            field_path: format!("shader.a.{}", "x".repeat(n - 9)),
            keyframes: vec![TimelineKeyframe {
                time_secs: 0.0,
                value: KeyframeValue::F32(1.0),
                interpolation: TimelineInterpolation::Step,
            }],
        };
        let result = TimelineAsset::new(1.0, vec![track]);
        assert_eq!(result.is_ok(), n == 1021);
        #[cfg(feature = "cooked")]
        if let Ok(asset) = result {
            assert_eq!(
                TimelineAsset::from_cooked(&asset.encode_cooked().unwrap()).unwrap(),
                asset
            );
        }
    }
}

#[test]
fn signed_zero_markers_preserve_authored_order() {
    let markers = [(0., "a"), (-0., "b")].map(|(time_secs, name)| SignalMarker {
        time_secs,
        name: name.into(),
        payload: None,
    });
    let asset = TimelineAsset::new(
        1.,
        vec![TimelineTrack::Signal {
            name: "test".into(),
            markers: markers.into(),
        }],
    )
    .unwrap();
    let mut session = SharedTimelinePreviewSession::new(asset);
    session.play();
    let frame = session.tick(0.1);
    assert_eq!(
        frame
            .signals
            .iter()
            .map(|(_, m)| m.name.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
}
