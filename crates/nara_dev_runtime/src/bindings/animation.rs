use super::{view::*, *};
use nara_ecs::Entity;
pub(super) fn install(p: &mut DevRuntimeProviders) {
    let previous = p.condition_handler.take();
    p.set_condition_handler(Arc::new(move |w, c| {
        let StepUntilCondition::AnimationState {
            entity,
            clip,
            playing,
        } = c
        else {
            return previous.as_ref().ok_or("unsupported condition")?(w, c);
        };
        let e = find(w, entity)?;
        Ok(players(w, e).iter().any(|v| {
            clip.as_ref().is_none_or(|name| v["clip"] == *name)
                && playing.is_none_or(|p| v["playing"] == p)
        }))
    }));
    p.register_observe_view(ObserveView::Animation, Arc::new(observe));
}
fn observe(
    w: &World,
    q: &ObserveRequest,
    s: SessionSampleStamp,
) -> Result<ObserveResponse, String> {
    let mut items = vec![];
    let mut warnings = vec![];
    let mut total = 0;
    for e in entities(w) {
        for player in players(w, e) {
            total += 1;
            if !player["warning"].is_null() && warnings.len() < 32 {
                warnings.push(json!({"entity":label(w,e),"warning":player["warning"]}))
            }
            if items.len() < q.filter.limit.unwrap_or(128) {
                items.push(player)
            }
        }
    }
    let data = json!({"items":items,"warnings":warnings});
    #[cfg(feature = "animation")]
    let data = {
        let mut data = data;
        use nara_animation::graph::AnimationEvent;
        use nara_ecs::Messages;
        let events = w
            .get_resource::<Messages<AnimationEvent>>()
            .map(|m| {
                m.get_cursor()
                    .read(m)
                    .take(32)
                    .map(|e| {
                        json!({
                           "entity":label(w,e.entity),"marker":e.marker_name,
                           "time":e.time.as_secs_f32(),"clip":format!("{:?}",e.clip)
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        data["events"] = json!(events);
        data
    };
    let mut r = response(q, s, total, data);
    r.truncated = items.len() < total;
    Ok(r)
}
fn players(w: &World, e: Entity) -> Vec<Value> {
    let mut rows = vec![];
    #[cfg(feature = "sprite-anim")]
    if let Some(p) = w.get::<nara_sprite_anim::SpriteAnimator>(e) {
        #[cfg(feature = "asset")]
        let warning = match w
            .get_resource::<nara_asset::Assets<nara_sprite_anim::SpriteAnimationSet>>()
            .and_then(|a| a.get(p.set()))
        {
            None => Some("unloaded clip handle"),
            Some(set) if set.get(p.clip()).is_none() => Some("missing clip name"),
            _ => None,
        };
        #[cfg(not(feature = "asset"))]
        let warning = (!w
            .get::<nara_sprite_anim::SpriteFrameState>(e)
            .is_some_and(|f| f.region.is_some()))
        .then_some("no sampled frame");
        rows.push(json!({"entity":label(w,e),"kind":"SpriteAnimator","clip":p.clip(),
            "handle":format!("{:?}",p.set()),"frame_index":w.get::<nara_sprite_anim::SpriteFrameState>(e).map(|s|s.frame_index),
            "playing":p.is_playing(),"speed":p.speed(),
            "state":if warning.is_some(){"WaitingForClip"}else if p.is_playing(){"Playing"}else{"Paused"},"warning":warning}));
    }
    #[cfg(feature = "animation")]
    {
        use nara_animation::{AnimationPlayer, graph::AnimationGraphPlayer};
        if let Some(p) = w.get::<AnimationPlayer>(e) {
            let warning = p.error().map(ToString::to_string);
            #[cfg(feature = "asset")]
            let warning = warning.or_else(|| {
                w.get_resource::<nara_asset::Assets<nara_animation::PropertyAnimationClip>>()
                    .and_then(|a| a.get(p.clip()))
                    .is_none()
                    .then(|| "unloaded clip".to_owned())
            });
            rows.push(
                json!({"entity":label(w,e),"kind":"AnimationPlayer","clip":format!("{:?}",p.clip()),
            "playing":p.is_playing(),"elapsed":p.elapsed().as_secs_f32(),"warning":warning}),
            );
        }
        if let Some(p) = w.get::<AnimationGraphPlayer>(e) {
            let warning = p.error().map(ToString::to_string);
            #[cfg(feature = "asset")]
            let warning = warning.or_else(|| {
                w.get_resource::<nara_asset::Assets<nara_animation::graph::AnimationGraph>>()
                    .and_then(|a| a.get(p.graph()))
                    .is_none()
                    .then(|| "unloaded graph".to_owned())
            });
            rows.push(json!({"entity":label(w,e),"kind":"AnimationGraphPlayer","graph":format!("{:?}",p.graph()),"clip":p.current_state(),
            "elapsed":p.state_elapsed().map(|d|d.as_secs_f32()),"warning":warning}));
        }
    }
    #[cfg(feature = "animation")]
    {
        // Skeletal types are owned by the game and require its skeletal-3d feature.
        // Component metadata remains readable without linking the skeletal plugin here.
        for id in w.entity(e).archetype().components() {
            let Some(info) = w.components().get_info(*id) else {
                continue;
            };
            let name = info.name().to_string();
            if matches!(
                name.rsplit("::").next(),
                Some("AnimationRetarget3d" | "MeshSkin3d")
            ) {
                rows.push(json!({"entity":label(w,e),"kind":name,"diagnostics":"component present, typed data unavailable"}));
            }
        }
    }
    #[cfg(all(feature = "animation", feature = "render-data"))]
    if let Some(skin) = w.get::<nara_render_data::SkinnedMesh>(e) {
        let joints = skin.joint_matrices();
        let invalid = joints.iter().filter(|m| !m.is_finite()).count();
        rows.push(json!({"entity":label(w,e),"kind":"SkinnedMesh","joint_count":joints.len(),
            "invalid_matrices":invalid,"warning":(invalid>0).then_some("nonfinite joint matrices")}));
    }
    rows
}
