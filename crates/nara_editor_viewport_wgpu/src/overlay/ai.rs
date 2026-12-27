use super::*;
use nara_render_frame::AiOverlaySnapshot;

impl PreviewScene {
    /// Replace the committed sample without changing the display toggle.
    pub fn set_ai_overlay(&mut self, snapshot: &AiOverlaySnapshot) {
        self.ai_overlay.clone_from(snapshot);
    }

    pub fn ai_overlay(&self) -> &AiOverlaySnapshot {
        &self.ai_overlay
    }

    pub fn clear_ai_overlay(&mut self) {
        self.ai_overlay = Default::default();
    }
}

pub(super) fn append_2d(ai: bool, snapshot: &AiOverlaySnapshot, frame: &mut OverlayFrame) {
    if ai {
        lines(snapshot, Vec3::Y, |from, to, stroke| {
            frame.primitives.push(OverlayPrimitive::Line {
                from: from.truncate(),
                to: to.truncate(),
                stroke,
            })
        });
    }
}

pub(super) fn append_3d(ai: bool, snapshot: &AiOverlaySnapshot, frame: &mut OverlayFrame3d) {
    if ai {
        let axis = Vec3::from_array(snapshot.plane.secondary_axis());
        lines(snapshot, axis, |from, to, stroke| {
            frame.primitives.push(OverlayPrimitive3d::Line {
                from,
                to,
                stroke,
                depth: DepthMode3d::DepthDimmed {
                    occluded_alpha_scale: 0.35,
                },
            })
        });
    }
}

// The four batches enforce independent caps on insertion. Emit directly into the frame.
fn lines(
    snapshot: &AiOverlaySnapshot,
    axis: Vec3,
    mut emit: impl FnMut(Vec3, Vec3, OverlayStroke),
) {
    let normal = Vec3::X.cross(axis);
    for cell in snapshot.influence_cells.as_slice() {
        let t = cell.influence.clamp(-1., 1.) * 0.5 + 0.5;
        let stroke = OverlayStroke::new(Color::rgba(t, 0.28, 1. - t, 0.85), 1.5);
        let center = Vec3::from_array(cell.center);
        let x = Vec3::X * cell.half_extents[0];
        let y = axis * cell.half_extents[1];
        let corners = [
            center - x - y,
            center + x - y,
            center + x + y,
            center - x + y,
        ];
        for i in 0..4 {
            emit(corners[i], corners[(i + 1) % 4], stroke);
        }
    }
    for arrow in snapshot.flow_arrows.as_slice() {
        let stroke = OverlayStroke::new(Color::rgb(0.1, 0.85, 1.), 2.);
        let start = Vec3::from_array(arrow.start);
        let end = Vec3::from_array(arrow.end);
        let delta = end - start;
        let base = end - delta * 0.28;
        let side = normal.cross(delta).try_normalize().unwrap_or(Vec3::X) * delta.length() * 0.16;
        emit(start, end, stroke);
        emit(end, base + side, stroke);
        emit(end, base - side, stroke);
    }
    for line in snapshot.target_lines.as_slice() {
        emit(
            line.start.into(),
            line.end.into(),
            OverlayStroke::new(Color::rgb(1., 0.68, 0.08), 2.),
        );
    }
    for point in snapshot.eqs_candidates.as_slice() {
        let center = Vec3::from_array(point.position);
        let (color, size) = if point.selected {
            (Color::rgb(0.2, 1., 0.4), 0.2)
        } else {
            (Color::rgb(1., 0.22, 0.18), 0.13)
        };
        let stroke = OverlayStroke::new(color, 2.5);
        for dir in if point.selected {
            [Vec3::X, axis]
        } else {
            [Vec3::X + axis, Vec3::X - axis]
        } {
            emit(center - dir * size, center + dir * size, stroke);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_render_frame::ai_overlay::*;

    fn sample() -> AiOverlaySnapshot {
        let mut s = AiOverlaySnapshot::default();
        s.flow_arrows.push(AiFlowArrow {
            start: [0.; 3],
            end: [1., 0., 0.],
        });
        for influence in [-1., 1.] {
            s.influence_cells.push(AiInfluenceCell {
                center: [influence, 0., 0.],
                half_extents: [0.5, 0.5],
                influence,
            });
            s.eqs_candidates.push(AiEqsCandidate {
                position: [influence, 0., 0.],
                selected: influence > 0.,
                ..Default::default()
            });
        }
        s.target_lines.push(AiTargetLine {
            start: [-1., -1., 0.],
            end: [1., 1., 0.],
            ..Default::default()
        });
        s
    }

    #[test]
    fn deterministic_planes_depth_and_opt_in() {
        let s = AiOverlaySnapshot {
            plane: AiOverlayPlane::Xz,
            ..sample()
        };
        let mut flat = OverlayFrame::default();
        let mut spatial = OverlayFrame3d::default();
        append_2d(false, &s, &mut flat);
        append_3d(false, &s, &mut spatial);
        assert!(flat.primitives.is_empty() && spatial.primitives.is_empty());
        for _ in 0..2 {
            append_2d(true, &s, &mut flat);
            append_3d(true, &s, &mut spatial);
        }
        assert_eq!(flat.primitives[..16], flat.primitives[16..]);
        assert_eq!(spatial.primitives[..16], spatial.primitives[16..]);
        for (i, (a, b)) in flat
            .primitives
            .iter()
            .zip(&spatial.primitives)
            .take(16)
            .enumerate()
        {
            let OverlayPrimitive::Line { from, to, stroke } = *a else {
                panic!()
            };
            let OverlayPrimitive3d::Line {
                from: x,
                to: y,
                stroke: other,
                depth,
            } = *b
            else {
                panic!()
            };
            assert_eq!(
                depth,
                DepthMode3d::DepthDimmed {
                    occluded_alpha_scale: 0.35
                }
            );
            assert_eq!(stroke, other);
            if i != 11 {
                assert_eq!(from, Vec2::new(x.x, x.z));
                assert_eq!(to, Vec2::new(y.x, y.z));
            }
        }
        let stroke = |i: usize| match flat.primitives[i] {
            OverlayPrimitive::Line { stroke, .. } => stroke,
            _ => panic!(),
        };
        assert_ne!(stroke(0), stroke(4));
        assert_ne!(stroke(12), stroke(14));
    }

    #[test]
    fn saturated_flow_preserves_target_lines_and_truncation() {
        let mut s = sample();
        for _ in 0..MAX_AI_FLOW_ARROWS {
            s.flow_arrows.push(AiFlowArrow::default());
        }
        let mut scene = PreviewScene::new().unwrap();
        assert!(!scene.ai);
        scene.set_ai_overlay(&s);
        assert!(scene.ai_overlay().flow_arrows.truncated());
        assert!(!scene.ai_overlay().target_lines.truncated());
        let mut frame = OverlayFrame3d::default();
        append_3d(true, scene.ai_overlay(), &mut frame);
        assert_eq!(frame.primitives.len(), MAX_AI_FLOW_ARROWS * 3 + 13);
    }

    #[test]
    fn simulation_plane_controls_cells_arrowheads_and_markers() {
        for plane in [AiOverlayPlane::Xy, AiOverlayPlane::Xz] {
            let mut snapshot = AiOverlaySnapshot {
                plane,
                ..Default::default()
            };
            snapshot.flow_arrows.push(AiFlowArrow {
                start: [0.; 3],
                end: plane.delta([0., 1.]),
            });
            snapshot.influence_cells.push(AiInfluenceCell {
                center: [0., 0., 0.],
                half_extents: [1., 2.],
                influence: 0.5,
            });
            snapshot.eqs_candidates.push(AiEqsCandidate {
                position: [0., 0., 0.],
                selected: true,
                ..Default::default()
            });
            let mut frame = OverlayFrame3d::default();
            append_3d(true, &snapshot, &mut frame);
            let axis = Vec3::from_array(plane.secondary_axis());
            let line = |i: usize| match frame.primitives[i] {
                OverlayPrimitive3d::Line { from, to, .. } => (from, to),
                _ => panic!(),
            };
            assert_eq!(line(1).1 - line(1).0, axis * 4.);
            assert_eq!(line(4), (Vec3::ZERO, axis));
            for (i, sign) in [(5, -1.), (6, 1.)] {
                assert_eq!(line(i), (axis, axis * 0.72 + Vec3::X * sign * 0.16));
            }
            assert_eq!(line(8), (-axis * 0.2, axis * 0.2));
        }
    }
}
