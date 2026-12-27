use crate::*;
use krisix::prelude::TargetKey;
use nara_app::{App, CoreStage, FixedRestoreGeneration, PluginError};
use nara_core::{Color, Vec2, Vec3};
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
        ..Default::default()
    };
    #[cfg(feature = "spatial")]
    for id in rt.kernel.live_agent_ids() {
        let Some(&start) = view.positions.get(&TargetKey::Entity(id.0)) else {
            continue;
        };
        if let Some(s) = rt.spatial() {
            if let Some(row) = s.observe(id, view) {
                let [x, y, z] = start;
                let [dx, dy] = row.flow;
                if [dx, dy] != [0.; 2] {
                    out.flow_arrows.push(AiFlowArrow {
                        start,
                        end: [x + dx, y + dy, z],
                    });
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
    let mut line = |a: [f32; 3], b: [f32; 3], color| {
        if g.two_d.remaining_lines() > 0 {
            g.two_d
                .line(Vec2::new(a[0], a[1]), Vec2::new(b[0], b[1]), color);
        }
        if g.three_d.remaining_lines() > 0 {
            g.three_d
                .line(Vec3::from_array(a), Vec3::from_array(b), color);
        }
    };
    for t in o.target_lines.as_slice() {
        line(t.start, t.end, Color::rgb(1., 0.3, 0.1));
    }
    for c in o.eqs_candidates.as_slice() {
        let [x, y, z] = c.position;
        let color = if c.selected {
            Color::WHITE
        } else {
            Color::rgb(1., 0.8, 0.)
        };
        line([x - 0.1, y, z], [x + 0.1, y, z], color);
        line([x, y - 0.1, z], [x, y + 0.1, z], color);
    }
    for a in o.flow_arrows.as_slice() {
        let color = Color::rgb(0., 0.8, 1.);
        line(a.start, a.end, color);
        let [x, y, z] = a.end;
        let dx = x - a.start[0];
        let dy = y - a.start[1];
        for k in [-0.15, 0.15] {
            line(
                a.end,
                [x - 0.3 * dx + k * dy, y - 0.3 * dy - k * dx, z],
                color,
            );
        }
    }
    for c in o.influence_cells.as_slice() {
        let [x, y, z] = c.center;
        let [u, v] = c.half_extents;
        let p = [
            [x - u, y - v, z],
            [x + u, y - v, z],
            [x + u, y + v, z],
            [x - u, y + v, z],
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
