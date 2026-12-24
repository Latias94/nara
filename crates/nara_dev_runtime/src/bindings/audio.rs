use super::{view::*, *};
use nara_audio::{
    AudioListener3d, AudioMixer, AudioPlayback, AudioPlayer, AudioVoiceDiagnostics, SpatialAudio2d,
    SpatialAudio3d,
};
pub(super) fn install(p: &mut DevRuntimeProviders) {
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
            .map(|a| format!("{:?}", a.state()))
            .unwrap_or_else(|| "Stopped".into());
        playing += usize::from(state == "Playing");
        if players.len() >= q.filter.limit.unwrap_or(128) {
            continue;
        }
        let row = json!({"entity":label(w,e),"state":state,"volume":player.volume,"bus":player.bus.as_str(),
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
                    json!({"bus":id.as_str(),"volume":m.bus_settings(&id).map(|v|v.volume),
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
        json!({"players":players,"playing":playing,"listeners":listeners,"buses":buses,"output":mixer.map(|m|format!("{:?}",m.output())),
        "physical_voices":voices.map(|v|v.physical_voices),"virtual_voices":voices.map(|v|v.virtual_voices)}),
    ))
}
