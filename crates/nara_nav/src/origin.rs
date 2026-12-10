use nara_ecs::{
    Query, Res, ResMut,
    bevy_ecs::{entity_disabling::Disabled, query::Allow},
};
use nara_scene::WorldOriginRebaseEvent;

use crate::{
    NavAgent3d, NavMeshQuery, NavTileBakeFocus, TiledNavMesh3d, steering::SteeringScratch,
};

pub(crate) fn rebase_navigation(
    event: Res<WorldOriginRebaseEvent>,
    mut query: ResMut<NavMeshQuery>,
    tiled: Option<ResMut<TiledNavMesh3d>>,
    focus: Option<ResMut<NavTileBakeFocus>>,
    mut scratch: ResMut<SteeringScratch>,
    mut agents: Query<&mut NavAgent3d, Allow<Disabled>>,
) {
    let delta = -event.delta;
    query.translate_origin(delta.as_dvec3());
    if let Some(mut tiled) = tiled {
        tiled.translate_origin(delta.as_dvec3());
    }
    if let Some(mut focus) = focus
        && let Some(point) = &mut focus.0
    {
        *point += delta;
    }
    scratch.translate_origin(delta);
    for mut agent in &mut agents {
        agent.translate_origin(delta);
    }
}
