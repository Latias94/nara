use std::thread;

use nara_app::profiling::{
    BudgetMetric, BudgetValue, BudgetViolation, ChromeTraceRecorder, GpuTraceSpan,
    RuntimeBudgetLimits, RuntimeBudgetSnapshot, TraceValue,
};
use nara_ecs::{Component, World};

#[test]
fn exports_complete_spans_and_counters_on_a_shared_microsecond_timeline() {
    let recorder = ChromeTraceRecorder::new(8);
    recorder.record_cpu_span(
        "frame\"\\\n\r\t\0\u{1f} é",
        "CPU",
        100,
        50,
        &[
            ("detail\"", TraceValue::Text("stage\\\u{8}\u{c}")),
            ("frame_index", TraceValue::Unsigned(7)),
            ("enabled", TraceValue::Bool(true)),
        ],
    );
    recorder.record_gpu_span(GpuTraceSpan {
        label: "target".into(),
        target: "main\"".into(),
        start_us: 120,
        duration_us: 20,
        frame_index: 7,
        scope_index: 0,
        parent: None,
        depth: 0,
        cpu_start_us: 101,
        cpu_duration_us: 10,
    });
    recorder.record_gpu_span(GpuTraceSpan {
        label: "opaque\n".into(),
        target: "main\"".into(),
        start_us: 125,
        duration_us: 10,
        frame_index: 7,
        scope_index: 1,
        parent: Some(0),
        depth: 1,
        cpu_start_us: 102,
        cpu_duration_us: 3,
    });
    recorder.record_counter("bytes", "budget", 140, &[("gpu", TraceValue::Number(52.5))]);
    recorder.record_counter(
        "missing",
        "budget",
        141,
        &[("gpu", TraceValue::Number(f64::NAN))],
    );
    let json = recorder.to_chrome_trace_json().unwrap();
    let cpu_track = track_ids(&json).next().unwrap();
    assert_ne!(cpu_track, "0");
    assert_eq!(json, concat!(
        r#"{"traceEvents":["#,
        r#"{"name":"frame\"\\\n\r\t\u0000\u001f é","cat":"CPU","ph":"X","pid":1,"tid":TRACK,"ts":100,"dur":50,"args":{"detail\"":"stage\\\b\f","frame_index":7,"enabled":true}},"#,
        r#"{"name":"target","cat":"gpu","ph":"X","pid":1,"tid":0,"ts":120,"dur":20,"args":{"target":"main\"","frame_index":7,"scope_index":0,"parent":null,"depth":0,"cpu_start_us":101,"cpu_duration_us":10}},"#,
        r#"{"name":"opaque\n","cat":"gpu","ph":"X","pid":1,"tid":0,"ts":125,"dur":10,"args":{"target":"main\"","frame_index":7,"scope_index":1,"parent":0,"depth":1,"cpu_start_us":102,"cpu_duration_us":3}},"#,
        r#"{"name":"bytes","cat":"budget","ph":"C","pid":1,"tid":TRACK,"ts":140,"args":{"gpu":52.5}},"#,
        r#"{"name":"missing","cat":"budget","ph":"C","pid":1,"tid":TRACK,"ts":141,"args":{"gpu":null}}"#,
        r#"],"displayTimeUnit":"ms"}"#,
    ).replace("TRACK", cpu_track));
    assert_eq!(recorder.dropped_events(), 0);
}

#[test]
fn evicts_oldest_events_and_keeps_thread_tracks_distinct() {
    let recorder = ChromeTraceRecorder::new(2);
    recorder.record_cpu_span("evicted", "cpu", 0, 1, &[]);
    recorder.record_cpu_span("main", "cpu", 1, 1, &[]);
    thread::scope(|scope| {
        scope.spawn(|| recorder.record_cpu_span("worker", "cpu", 2, 1, &[]));
    });
    let json = recorder.to_chrome_trace_json().unwrap();
    assert_eq!(recorder.dropped_events(), 1);
    assert!(!json.contains("evicted"));
    let tracks: Vec<_> = track_ids(&json).collect();
    assert_ne!(tracks[0], tracks[1]);
    assert!(tracks.iter().all(|&tid| tid != "0"));
    assert_eq!(json.matches(r#""ph":"X""#).count(), 2);
    let disabled = ChromeTraceRecorder::new(0);
    disabled.record_cpu_span("discarded", "cpu", 1, 1, &[]);
    assert_eq!(disabled.dropped_events(), 1);
    assert_eq!(
        disabled.to_chrome_trace_json().unwrap(),
        r#"{"traceEvents":[],"displayTimeUnit":"ms"}"#
    );
}

fn track_ids(json: &str) -> impl Iterator<Item = &str> {
    json.split(r#""tid":"#)
        .skip(1)
        .map(|event| event.split_once(',').unwrap().0)
}

#[cfg(feature = "profiling")]
#[test]
fn subscriber_records_runtime_frame_stage_system_and_command_spans() {
    use nara_app::{App, CoreStage};
    use nara_ecs::IntoSystem;

    let recorder = ChromeTraceRecorder::default();
    tracing::subscriber::with_default(recorder.clone(), || {
        let mut app = App::new();
        app.add_systems(
            CoreStage::Update,
            IntoSystem::into_system(profiled_system).with_name("profiled_system"),
        )
        .unwrap();
        app.update().unwrap();
        app.update_with_delta(nara_app::FixedTime::DEFAULT_TIMESTEP)
            .unwrap();
    });
    let json = recorder.to_chrome_trace_json().unwrap();
    for span in [
        "frame",
        "stage",
        "system",
        "system_commands",
        "nara.runtime.update",
        "nara.runtime.extract",
        "nara.runtime.post_update",
        "nara.runtime.fixed_update",
    ] {
        assert!(
            json.contains(&format!("\"name\":\"{span}\"")),
            "missing {span}: {json}"
        );
    }
    assert_eq!(json.matches(r#""name":"frame""#).count(), 2);
    assert!(json.contains("profiled_system"));
    assert!(json.contains(r#""frame":2"#), "{json}");
}

#[test]
fn disabled_phase_does_not_evaluate_fields() {
    let called = std::cell::Cell::new(false);
    nara_app::profile_scope!(
        "nara.test.disabled",
        expensive = {
            called.set(true);
            1
        }
    );
    assert!(!called.get());
}

#[cfg(feature = "profiling")]
fn profiled_system(mut commands: nara_ecs::Commands) {
    commands.spawn(Probe);
}

#[derive(Component)]
struct Probe;

#[derive(nara_ecs::Resource)]
struct InternalBudgetMarker;

#[test]
fn snapshots_live_entities_registered_archetypes_and_exact_budget_violations() {
    let mut world = World::new();
    let initial = RuntimeBudgetSnapshot::from_world(&world, 0, 0.0);
    world.insert_resource(InternalBudgetMarker);
    let after_resource = RuntimeBudgetSnapshot::from_world(&world, 0, 0.0);
    assert_eq!(after_resource.entity_count, initial.entity_count);
    assert_eq!(after_resource.archetype_count, initial.archetype_count);
    let empty = world.spawn_empty().id();
    world.spawn(Probe);
    assert!(world.despawn(empty));
    let snapshot = RuntimeBudgetSnapshot {
        gpu_frame_ms: Some(7.5),
        gpu_created_buffers: 2,
        gpu_created_textures: 1,
        gpu_idle_texture_bytes: 4_096,
        gpu_active_textures: 3,
        resident_asset_bytes: Some(u64::MAX),
        ..RuntimeBudgetSnapshot::from_world(&world, 24, 6.0)
    };
    assert_eq!(snapshot.frame_index, 24);
    assert_eq!(snapshot.entity_count, initial.entity_count + 1);
    assert_eq!(snapshot.archetype_count, initial.archetype_count + 1);
    let limits = RuntimeBudgetLimits {
        cpu_frame_ms: Some(5.0),
        gpu_frame_ms: Some(7.5),
        entity_count: Some(0),
        archetype_count: Some(1),
        gpu_created_buffers: Some(1),
        gpu_created_textures: Some(0),
        gpu_idle_texture_bytes: Some(4_095),
        gpu_active_textures: Some(2),
        resident_asset_bytes: Some(u64::MAX - 1),
    };
    let violations = snapshot.check_limits(&limits).unwrap_err();
    assert_eq!(
        violations
            .iter()
            .map(|violation| violation.metric)
            .collect::<Vec<_>>(),
        [
            BudgetMetric::CpuFrameMs,
            BudgetMetric::EntityCount,
            BudgetMetric::ArchetypeCount,
            BudgetMetric::GpuCreatedBuffers,
            BudgetMetric::GpuCreatedTextures,
            BudgetMetric::GpuIdleTextureBytes,
            BudgetMetric::GpuActiveTextures,
            BudgetMetric::ResidentAssetBytes,
        ]
    );
    assert_eq!(
        violations[0],
        BudgetViolation {
            metric: BudgetMetric::CpuFrameMs,
            actual: BudgetValue::Milliseconds(6.0),
            limit: BudgetValue::Milliseconds(5.0),
        }
    );
    assert_eq!(
        *violations.last().unwrap(),
        BudgetViolation {
            metric: BudgetMetric::ResidentAssetBytes,
            actual: BudgetValue::Count(u64::MAX),
            limit: BudgetValue::Count(u64::MAX - 1),
        }
    );
    assert!(
        snapshot
            .check_limits(&RuntimeBudgetLimits::default())
            .is_ok()
    );
    assert!(
        RuntimeBudgetSnapshot::from_world(&world, 25, 1.0)
            .check_limits(&RuntimeBudgetLimits {
                gpu_frame_ms: Some(0.0),
                resident_asset_bytes: Some(0),
                ..Default::default()
            })
            .is_ok()
    );
}

#[cfg(feature = "profiling")]
#[test]
fn exact_spans_use_the_current_clock_after_a_display_frame() {
    let recorder = ChromeTraceRecorder::default();
    let mut app = nara_app::App::new();
    let step = nara_app::FixedTime::DEFAULT_TIMESTEP;
    app.update_with_delta(step).unwrap();
    tracing::subscriber::with_default(recorder.clone(), || {
        assert_eq!(app.step_fixed(step).unwrap().status.frame, 2);
    });
    let json = recorder.to_chrome_trace_json().unwrap();
    for name in ["frame", "stage"] {
        let pattern = format!(r#""name":"{name}""#);
        let mut spans = json.split(&pattern).skip(1).peekable();
        assert!(spans.peek().is_some());
        for span in spans {
            assert!(
                span.split_once('}').unwrap().0.contains(r#""frame":2"#),
                "{span}"
            );
        }
    }
}

#[cfg(feature = "telemetry")]
#[test]
fn only_matching_display_metadata_publishes_a_display_key() {
    use nara_app::{App, FixedTime, RuntimeTelemetry};
    let mut app = App::new();
    let step = FixedTime::DEFAULT_TIMESTEP;
    app.update_with_delta(step).unwrap();
    let display = app.world().resource::<RuntimeTelemetry>().frame.unwrap();
    app.step_fixed(step).unwrap();
    let telemetry = app.world().resource::<RuntimeTelemetry>();
    assert_eq!(
        telemetry.display_key(display.session_epoch, 1),
        Some(display)
    );
    assert_eq!(telemetry.display_key(display.session_epoch, 2), None);
    assert_eq!(telemetry.history.back().unwrap().runtime_frame, 2);
}
