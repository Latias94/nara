//! World-space skeleton inspection for the ordinary editor overlay pass.

use nara_core::{Affine2, Color, Vec2};

use crate::{OverlayFrame, OverlayPrimitive, OverlayStroke};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Skeleton2dOverlayConfig {
    pub show_bones: bool,
    pub show_joints: bool,
    pub show_sockets: bool,
    pub highlight_bone: Option<usize>,
    pub show_weight_issues: bool,
}

/// A posed vertex with its original four influences and inspection result.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Skeleton2dOverlayVertex {
    pub position: Vec2,
    pub joints: [u16; 4],
    pub weights: [f32; 4],
    pub has_issue: bool,
}

/// Appends to the current frame in painter order. Joint positions and socket affines
/// use the same world space as the posed vertices. Radius is in world units.
pub fn emit_skeleton2d_overlay(
    frame: &mut OverlayFrame,
    config: Skeleton2dOverlayConfig,
    joints: &[Vec2],
    parents: &[Option<usize>],
    sockets: &[Affine2],
    vertices: &[Skeleton2dOverlayVertex],
    radius: f32,
) {
    if !radius.is_finite() || radius <= 0.0 || config == Skeleton2dOverlayConfig::default() {
        return;
    }
    let stroke = |index| {
        if config.highlight_bone == Some(index) {
            OverlayStroke::new(Color::rgb(1.0, 0.65, 0.08), 2.5)
        } else {
            OverlayStroke::new(Color::rgb(0.2, 0.72, 1.0), 1.5)
        }
    };
    let draw = &mut frame.primitives;
    if config.show_weight_issues || config.highlight_bone.is_some() {
        for vertex in vertices.iter().filter(|v| v.position.is_finite()) {
            let marker = if config.show_weight_issues && vertex.has_issue {
                OverlayStroke::new(Color::rgb(1.0, 0.02, 0.04), 7.0)
            } else if let Some(bone) = config.highlight_bone {
                let weight = vertex
                    .joints
                    .into_iter()
                    .zip(vertex.weights)
                    .filter(|(id, w)| usize::from(*id) == bone && w.is_finite())
                    .map(|(_, w)| w.max(0.0))
                    .sum::<f32>()
                    .clamp(0.0, 1.0);
                OverlayStroke::new(Color::rgb(weight, 0.6, 1.0 - weight), 4.0)
            } else {
                continue;
            };
            draw.push(OverlayPrimitive::Line {
                from: vertex.position,
                to: vertex.position,
                stroke: marker,
            });
        }
    }
    if config.show_bones {
        for (index, (&end, &parent)) in joints.iter().zip(parents).enumerate() {
            let Some(&start) = parent.and_then(|p| joints.get(p)) else {
                continue;
            };
            let delta = end - start;
            let Some(axis) = delta.try_normalize() else {
                continue;
            };
            let base = start + delta * 0.2;
            let side = axis.perp() * radius.min(delta.length() * 0.15);
            draw.push(OverlayPrimitive::Rect {
                corners: [start, base + side, end, base - side],
                stroke: stroke(index),
            });
        }
    }
    if config.show_joints {
        for (index, &center) in joints.iter().enumerate() {
            if center.is_finite() {
                draw.push(OverlayPrimitive::Circle {
                    center,
                    radius,
                    stroke: stroke(index),
                });
            }
        }
    }
    if config.show_sockets {
        for socket in sockets.iter().filter(|s| s.is_finite()) {
            for (axis, color) in [
                (socket.matrix2.x_axis, Color::rgb(1.0, 0.2, 0.12)),
                (socket.matrix2.y_axis, Color::rgb(0.15, 1.0, 0.28)),
            ] {
                if let Some(direction) = axis.try_normalize() {
                    let step = direction * radius;
                    draw.push(OverlayPrimitive::Line {
                        from: socket.translation - step,
                        to: socket.translation + step * 2.0,
                        stroke: OverlayStroke::new(color, 2.0),
                    });
                }
            }
        }
    }
}
