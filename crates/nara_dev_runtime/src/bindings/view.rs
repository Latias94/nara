pub(super) use nara_dev_protocol::session_rpc::*;
pub(super) use nara_ecs::World;
pub(super) use serde_json::{Value, json};

/// A sample explicitly published to the outer managed or headless runtime world.
#[cfg(feature = "net")]
#[derive(nara_ecs::Resource, Clone, Debug, Default)]
pub struct ObservedNetworkTelemetry(pub nara_net::telemetry::NetObserveSnapshot);

/// Publish after advancing the host, even when its simulation owns a separate world.
#[cfg(feature = "net")]
pub fn publish_network_telemetry(
    world: &mut World,
    snapshot: nara_net::telemetry::NetObserveSnapshot,
) {
    world.insert_resource(ObservedNetworkTelemetry(snapshot));
}

pub(super) fn response(
    q: &ObserveRequest,
    stamp: SessionSampleStamp,
    total_items: usize,
    returned_count: usize,
    data: Value,
) -> ObserveResponse {
    ObserveResponse {
        stamp,
        view: q.view,
        total_items,
        truncated: returned_count < total_items,
        data,
    }
}
#[cfg(any(
    feature = "scene",
    feature = "audio",
    feature = "render-data",
    feature = "animation",
    feature = "sprite-anim",
    feature = "physics-2d",
    feature = "physics-3d"
))]
pub(super) fn entities(w: &World) -> impl Iterator<Item = nara_ecs::Entity> + '_ {
    w.archetypes()
        .iter()
        .filter(|a| !a.contains(nara_ecs::bevy_ecs::resource::IS_RESOURCE))
        .flat_map(|a| a.entities().iter().map(|e| e.id()))
}
#[cfg(any(
    feature = "scene",
    feature = "render-data",
    feature = "animation",
    feature = "sprite-anim",
    feature = "physics-3d",
    feature = "picking-2d",
    feature = "picking-3d"
))]
pub(super) fn label(w: &World, e: nara_ecs::Entity) -> String {
    #[cfg(feature = "scene")]
    {
        if let Some(id) = w.get::<nara_scene::EntityIdentity>(e) {
            return id.0.to_string();
        }
        if let Some(n) = w.get::<nara_scene::Name>(e) {
            return n.0.clone();
        }
    }
    let _ = w;
    format!("{e:?}")
}
#[cfg(any(
    feature = "scene",
    feature = "render-data",
    feature = "animation",
    feature = "sprite-anim",
    feature = "physics-3d"
))]
pub(super) fn find(w: &World, id: &str) -> Result<nara_ecs::Entity, String> {
    let mut found = entities(w).filter(|&e| {
        #[cfg(feature = "scene")]
        if w.get::<nara_scene::Name>(e)
            .is_some_and(|n| n.as_str() == id)
        {
            return true;
        }
        label(w, e) == id || format!("{e:?}") == id
    });
    let e = found.next().ok_or_else(|| format!("unknown entity {id}"))?;
    if found.next().is_some() {
        return Err(format!("ambiguous entity {id}"));
    }
    Ok(e)
}

pub(crate) fn missing_target() -> Value {
    json!({"available":false,"reason":"target_unavailable"})
}
pub(crate) fn unavailable(q: &ObserveRequest, s: SessionSampleStamp) -> ObserveResponse {
    let domain = q.filter.causal.as_ref().unwrap().domain;
    let absent = json!({"domain":domain,"available":false,"reason":"provider_unavailable"});
    let data = match domain {
        CausalDomain::Lifecycle => json!({"lifecycle":absent}),
        CausalDomain::Input => json!({"input":absent}),
        _ => absent,
    };
    response(q, s, 0, 0, data)
}
