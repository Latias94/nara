use crate::*;
use krisix::prelude::TargetKey;
use nara_app::{App, CoreStage, FixedRestoreGeneration, PluginError};
use nara_core::{Color, Vec3};
use nara_ecs::{IntoScheduleConfigs, Res, ResMut};
use nara_render_frame::{DebugDrawDeveloperSet, DeveloperDebugGeometry, ai_overlay::*};

/// Presentation only. Never runs during fixed replay.
pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<AiOverlaySnapshot>()?.add_systems(
        CoreStage::Extract,
        extract
            .in_set(DebugDrawDeveloperSet::Populate)
            .after(DebugDrawDeveloperSet::Physics3d),
    )?;
    Ok(())
}
fn extract(
    rt: Option<Res<AiRuntime>>,
    generation: Option<Res<FixedRestoreGeneration>>,
    mut out: ResMut<AiOverlaySnapshot>,
    geometry: Option<ResMut<DeveloperDebugGeometry>>,
) {
    *out = Default::default();
    let Some(rt) = rt else { return };
    if rt.generation != generation.map_or(0, |g| g.get()) || rt.fault().is_some() {
        return;
    }
    *out = rt.overlay.clone();
    if let Some(mut g) = geometry {
        draw(&out, &mut g);
    }
}

/// Freeze geometry with the matching simulation revision. Extract can run
/// repeatedly while paused or after the host has updated its next read view.
pub(crate) fn project(
    rt: &AiRuntime,
    view: &AiReadView,
    tick: u64,
    digest: [u8; 32],
) -> AiOverlaySnapshot {
    let mut out = AiOverlaySnapshot {
        tick,
        digest,
        plane: rt.overlay_plane(),
        ..Default::default()
    };
    #[cfg(feature = "spatial")]
    for id in rt.kernel.live_agent_ids() {
        let Some(&start) = view.positions.get(&TargetKey::Entity(id.0)) else {
            continue;
        };
        if let Some(s) = rt.spatial() {
            if let Some(row) = s.observe(id, view) {
                let delta = out.plane.delta(row.flow);
                let end = [
                    start[0] + delta[0],
                    start[1] + delta[1],
                    start[2] + delta[2],
                ];
                if row.flow != [0.; 2] {
                    out.flow_arrows.push(AiFlowArrow { start, end });
                }
                out.influence_cells.push(AiInfluenceCell {
                    center: start,
                    half_extents: [0.5; 2],
                    influence: row.influence,
                });
            }
            if let Some(&q) = view.queries.get(&id)
                && let Some(rows) = s.eqs.ready_results_for_stamp(q, s.graph.source_stamp())
            {
                for (i, r) in rows.iter().enumerate() {
                    if let Some(&position) = view.positions.get(&r.target) {
                        out.eqs_candidates.push(AiEqsCandidate {
                            agent_id: id.0,
                            position,
                            score: r.score.get(),
                            selected: i == 0,
                        });
                    }
                }
            }
        }
    }
    for slot in rt.kernel.committed_slots() {
        let id = slot.key.agent;
        if let (Some(&start), Some(&end)) = (
            view.positions.get(&TargetKey::Entity(id.0)),
            view.positions.get(&slot.target),
        ) {
            out.target_lines.push(AiTargetLine {
                agent_id: id.0,
                start,
                end,
            });
        }
    }
    out
}
pub(crate) fn draw(o: &AiOverlaySnapshot, g: &mut DeveloperDebugGeometry) {
    let secondary = Vec3::from_array(o.plane.secondary_axis());
    let mut line = |a: Vec3, b: Vec3, color| {
        if g.two_d.remaining_lines() > 0 {
            g.two_d.line(a.truncate(), b.truncate(), color);
        }
        if g.three_d.remaining_lines() > 0 {
            g.three_d.line(a, b, color);
        }
    };
    for t in o.target_lines.as_slice() {
        line(t.start.into(), t.end.into(), Color::rgb(1., 0.3, 0.1));
    }
    for c in o.eqs_candidates.as_slice() {
        let color = if c.selected {
            Color::WHITE
        } else {
            Color::rgb(1., 0.8, 0.)
        };
        let center = Vec3::from_array(c.position);
        for axis in [Vec3::X, secondary] {
            line(center - axis * 0.1, center + axis * 0.1, color);
        }
    }
    for a in o.flow_arrows.as_slice() {
        let color = Color::rgb(0., 0.8, 1.);
        let start = Vec3::from_array(a.start);
        let end = Vec3::from_array(a.end);
        line(start, end, color);
        let delta = end - start;
        let side = Vec3::X.cross(secondary).cross(delta);
        for k in [-0.15, 0.15] {
            line(end, end - delta * 0.3 + side * k, color);
        }
    }
    for c in o.influence_cells.as_slice() {
        let center = Vec3::from_array(c.center);
        let u = Vec3::X * c.half_extents[0];
        let v = secondary * c.half_extents[1];
        let p = [
            center - u - v,
            center + u - v,
            center + u + v,
            center - u + v,
        ];
        for i in 0..4 {
            line(
                p[i],
                p[(i + 1) % 4],
                Color::rgb(0.2, c.influence.min(1.), 0.4),
            );
        }
    }
}
