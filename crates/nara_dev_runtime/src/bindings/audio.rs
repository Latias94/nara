use super::{view::*, *};
use nara_audio::{
    AudioListener3d, AudioMixer, AudioPlayback, AudioPlayer, AudioVoiceDiagnostics, SpatialAudio2d,
    SpatialAudio3d,
};
pub(super) fn install(p: &mut DevRuntimeProviders) {
    p.causal_views
        .entry(CausalDomain::Audio)
        .or_insert_with(|| Arc::new(causal));
    p.register_observe_view(ObserveView::Audio, Arc::new(observe));
}
fn observe(
    w: &World,
    q: &ObserveRequest,
    s: SessionSampleStamp,
) -> Result<ObserveResponse, String> {
    let mixer = w.get_resource::<AudioMixer>();
    let mut players = vec![];
    let mut listeners = 0;
    let mut playing = 0;
    let mut total = 0;
    for e in entities(w) {
        listeners += usize::from(w.get::<AudioListener3d>(e).is_some());
        let Some(player) = w.get::<AudioPlayer>(e) else {
            continue;
        };
        total += 1;
        let state = w
            .get::<AudioPlayback>(e)
            .map(|a| match a.state() {
                nara_audio::PlaybackState::Idle => "Idle",
                nara_audio::PlaybackState::WaitingForClip => "WaitingForClip",
                nara_audio::PlaybackState::Playing => "Playing",
                nara_audio::PlaybackState::Virtual => "Virtual",
                nara_audio::PlaybackState::Paused => "Paused",
                nara_audio::PlaybackState::Stopped => "Stopped",
                nara_audio::PlaybackState::Finished => "Finished",
                nara_audio::PlaybackState::Failed => "Failed",
            })
            .unwrap_or("Stopped");
        playing += usize::from(state == "Playing");
        if players.len() >= q.filter.limit.unwrap_or(128) {
            continue;
        }
        let row = json!({"entity":e.to_bits(),"state":state,"volume":player.volume,
        "spatial_3d":w.get::<SpatialAudio3d>(e).is_some(),"spatial_2d":w.get::<SpatialAudio2d>(e).is_some()});
        #[cfg(feature = "asset")]
        let row = {
            let mut row = row;
            if let Some(clip) = w
                .get_resource::<nara_asset::Assets<nara_audio::AudioClip>>()
                .and_then(|a| a.get(player.clip))
            {
                let mut peak = 0f32;
                let mut frames = 0;
                for frame in (0..1024).map_while(|i| clip.sample_frame(i)) {
                    peak = peak.max(frame[0].abs()).max(frame[1].abs());
                    frames += 1;
                }
                row["pcm"] = json!({"frames":clip.frame_count(),"sample_rate":clip.sample_rate(),"sampled_frames":frames,"peak":peak});
            }
            row
        };
        players.push(row);
    }
    let buses = mixer
        .map(|m| {
            m.meter_snapshot()
                .into_iter()
                .map(|(id, meter)| {
                    json!({"volume":m.bus_settings(&id).map(|v|v.volume),
        "paused":m.bus_paused(&id),"peak":[meter.peak_left,meter.peak_right]})
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let voices = w.get_resource::<AudioVoiceDiagnostics>();
    Ok(response(
        q,
        s,
        total,
        players.len(),
        json!({"players":players,"playing":playing,"listeners":listeners,"buses":buses,"output":mixer.map(|m|match m.output(){nara_audio::AudioOutput::Device=>"Device",nara_audio::AudioOutput::Mock=>"Mock"}),
        "physical_voices":voices.map(|v|v.physical_voices),"virtual_voices":voices.map(|v|v.virtual_voices)}),
    ))
}

fn causal(w: &World, q: &ObserveRequest, s: SessionSampleStamp) -> Result<ObserveResponse, String> {
    use nara_audio::{AudioWhyDecision, MasteringProfile};
    let target = q.filter.causal.as_ref().unwrap().target_id;
    let (v, decision) = if let Some((snapshot, why)) = w
        .get_resource::<crate::providers::ObservedCausality>()
        .and_then(|p| p.audio)
    {
        (snapshot, why.filter(|d| Some(d.event_id()) == target))
    } else if let Some(m) = w.get_resource::<AudioMixer>() {
        (m.causal_snapshot(), target.and_then(|id| m.causal_why(id)))
    } else {
        return Ok(unavailable(q, s));
    };
    if !v.available {
        return Ok(unavailable(q, s));
    }
    let profile = match v.profile {
        MasteringProfile::ProductionSafe => 0,
        MasteringProfile::LowLatency => 1,
        MasteringProfile::Custom(_) => 2,
        MasteringProfile::Measurement => 3,
    };
    let mut data = json!({
        "available":true, "audio_epoch":v.audio_epoch.map(|e|e.get()), "profile":profile,
        "transport":diagnostic_fields!(v.transport; sample_rate,rendered_frame,
            estimated_audible_frame,estimated_latency_ms),
        "voices":diagnostic_fields!(v.voices; physical,virtual_voices,retiring,
            promotions,demotions,stolen,rejected),
        "master":diagnostic_fields!(v.master; pre_limiter_peak,post_limiter_peak,
            gain_reduction_db,nonfinite_samples,hard_clip_samples,limiter_delay_frames,rendered_frame),
        "realtime":diagnostic_fields!(v.realtime; command_capacity,command_backlog,
            command_high_watermark,late_commands,rejected_commands,retirement_backlog,
            underruns,underrun_frames,buffered_frames,target_buffer_frames),
        "music":diagnostic_fields!(v.music; state_id,pending_id,transition_frame,beat,bar),
        "rollback":diagnostic_fields!(v.rollback; confirmed_tick,pending,deduplicated,
            cancelled,duplicate_starts,grace_fades),
        "acoustics":diagnostic_fields!(v.acoustics; ray_budget,rays_used,deferred,active_zones,wet_sends)
    });
    if target.is_some() {
        let voice = |v: nara_audio::VoiceId| json!([v.slot, v.generation]);
        data["why"] = match decision {
            Some(AudioWhyDecision::Voice {
                event_id,
                requested_frame,
                decision: d,
                group_limit,
                active_in_group,
                candidate_gain_db,
            }) => {
                json!({"event_id":event_id,"requested_frame":requested_frame,"request_id":d.request_id,"voice":d.voice.map(voice),"victim":d.victim.map(voice),"outcome":d.outcome as u8,"reason":d.reason as u8,"group_limit":group_limit,"active_in_group":active_in_group,"candidate_gain_db":candidate_gain_db,"bus_id":d.bus.0,"audio_epoch":d.epoch.get()})
            }
            Some(AudioWhyDecision::SidechainActive {
                event_id,
                bus_id,
                sidechain_bus_id,
                threshold_db,
                detector_db,
                gain_reduction_db,
                attack_frames,
                release_frames,
            }) => {
                json!({"event_id":event_id,"bus_id":bus_id.0,"sidechain_bus_id":sidechain_bus_id.0,"threshold_db":threshold_db,"detector_db":detector_db,"gain_reduction_db":gain_reduction_db,"attack_frames":attack_frames,"release_frames":release_frames})
            }
            None => missing_target(),
        };
    }
    Ok(response(q, s, 1, 1, data))
}
