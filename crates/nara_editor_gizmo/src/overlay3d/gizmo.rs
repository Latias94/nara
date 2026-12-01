use nara_core::{Color, Quat, Vec3};

use crate::OverlayStroke;

use super::{DepthMode3d, OverlayPrimitive3d};

/// Emphasis supplied by the caller's interaction state for a single handle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GizmoHighlight3d {
    #[default]
    Idle,
    Hovered,
    Active,
}

/// World-space geometry of one interactive handle. The caller provides the same dimensions used
/// for hit testing and computes world sizes from the current view's world units per pixel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GizmoShape3d {
    Arrow {
        origin: Vec3,
        direction: Vec3,
        length: f32,
        head_length: f32,
        head_radius: f32,
    },
    Quad {
        corners: [Vec3; 4],
    },
    Ring {
        center: Vec3,
        normal: Vec3,
        radius: f32,
    },
    Cube {
        center: Vec3,
        half_extent: f32,
        rotation: Quat,
        /// Origin of the optional axis shaft. The uniform scale handle can omit it.
        shaft_origin: Option<Vec3>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GizmoVisual3d {
    pub shape: GizmoShape3d,
    pub color: Color,
    pub highlight: GizmoHighlight3d,
}

/// Styles translate, rotate, and scale geometry as depth-dimmed overlay primitives.
/// Hovered and active handles mix in gold and draw after idle handles.
#[must_use]
pub fn gizmo_3d_primitives(
    handles: impl IntoIterator<Item = GizmoVisual3d>,
    occluded_alpha_scale: f32,
) -> Vec<OverlayPrimitive3d> {
    let mut idle = Vec::new();
    let mut hovered = Vec::new();
    let mut active = Vec::new();
    let depth = DepthMode3d::DepthDimmed {
        occluded_alpha_scale,
    };
    for handle in handles {
        let (accent, width, fill_alpha, output) = match handle.highlight {
            GizmoHighlight3d::Idle => (0.0, 2.0, 0.28, &mut idle),
            GizmoHighlight3d::Hovered => (0.5, 2.5, 0.44, &mut hovered),
            GizmoHighlight3d::Active => (0.75, 3.0, 0.60, &mut active),
        };
        let Color { r, g, b, a } = handle.color;
        let mix = |value, gold| value + (gold - value) * accent;
        let color = Color::rgba(mix(r, 1.0), mix(g, 0.75), mix(b, 0.25), a);
        let fill = Color {
            a: a * fill_alpha,
            ..color
        };
        let stroke = OverlayStroke::new(color, width);
        match handle.shape {
            GizmoShape3d::Arrow {
                origin,
                direction,
                length,
                head_length,
                head_radius,
            } => {
                output.push(OverlayPrimitive3d::Arrow {
                    origin,
                    direction,
                    length,
                    head_length,
                    head_radius,
                    shaft_width_px: width,
                    color,
                    depth,
                });
            }
            GizmoShape3d::Quad { corners } => {
                output.push(OverlayPrimitive3d::Quad {
                    corners,
                    color: fill,
                    depth,
                });
                for (i, from) in corners.into_iter().enumerate() {
                    output.push(OverlayPrimitive3d::Line {
                        from,
                        to: corners[(i + 1) % corners.len()],
                        stroke,
                        depth,
                    });
                }
            }
            GizmoShape3d::Ring {
                center,
                normal,
                radius,
            } => {
                output.push(OverlayPrimitive3d::Ring {
                    center,
                    normal,
                    radius,
                    stroke,
                    depth,
                });
            }
            GizmoShape3d::Cube {
                center,
                half_extent,
                rotation,
                shaft_origin,
            } => {
                if let Some(from) = shaft_origin {
                    let offset = center - from;
                    let distance = offset.length();
                    if distance.is_finite() && half_extent > 0.0 && distance > half_extent {
                        let to = center - offset * (half_extent / distance);
                        output.push(OverlayPrimitive3d::Line {
                            from,
                            to,
                            stroke,
                            depth,
                        });
                    }
                }
                output.push(OverlayPrimitive3d::Cube {
                    center,
                    half_extent,
                    rotation,
                    color,
                    depth,
                });
            }
        }
    }
    idle.append(&mut hovered);
    idle.append(&mut active);
    idle
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn center_translate_handles_draw_after_idle_with_stronger_fill_and_edges() {
        let corners = [
            Vec3::new(-1.0, -1.0, 0.0),
            Vec3::new(1.0, -1.0, 0.0),
            Vec3::new(1.0, 1.0, 0.0),
            Vec3::new(-1.0, 1.0, 0.0),
        ];
        let handles = [
            GizmoHighlight3d::Active,
            GizmoHighlight3d::Idle,
            GizmoHighlight3d::Hovered,
        ];
        let primitives = gizmo_3d_primitives(
            handles.map(|highlight| GizmoVisual3d {
                shape: GizmoShape3d::Quad { corners },
                color: Color::rgb(1.0, 0.0, 0.0),
                highlight,
            }),
            0.25,
        );
        assert_eq!(primitives.len(), 15);
        for (group, (alpha, width, green, blue)) in primitives.chunks_exact(5).zip([
            (0.28, 2.0, 0.0, 0.0),
            (0.44, 2.5, 0.375, 0.125),
            (0.60, 3.0, 0.5625, 0.1875),
        ]) {
            let OverlayPrimitive3d::Quad {
                corners: drawn,
                color,
                depth,
            } = group[0]
            else {
                panic!("each planar handle starts with its fill");
            };
            assert_eq!(drawn, corners);
            assert_eq!(
                depth,
                DepthMode3d::DepthDimmed {
                    occluded_alpha_scale: 0.25
                }
            );
            assert_eq!(color, Color::rgba(1.0, green, blue, alpha));
            for (index, line) in group[1..].iter().enumerate() {
                let OverlayPrimitive3d::Line {
                    from, to, stroke, ..
                } = *line
                else {
                    panic!("a planar handle has four outline segments");
                };
                assert_eq!(from, corners[index]);
                assert_eq!(to, corners[(index + 1) % 4]);
                assert_eq!(
                    stroke,
                    OverlayStroke::new(Color::rgb(1.0, green, blue), width)
                );
            }
        }
    }

    #[test]
    fn highlights_preserve_arrow_ring_and_scale_dimensions_and_distinguish_white_handles() {
        let origin = Vec3::new(1.0, 2.0, 3.0);
        let center = origin + Vec3::Z;
        let rotation = Quat::from_rotation_y(0.25);
        let arrow = GizmoShape3d::Arrow {
            origin,
            direction: Vec3::X,
            length: 4.0,
            head_length: 0.75,
            head_radius: 0.25,
        };
        let ring = GizmoShape3d::Ring {
            center,
            normal: Vec3::Y,
            radius: 2.0,
        };
        let cube = |shaft_origin| GizmoShape3d::Cube {
            center,
            half_extent: 0.25,
            rotation,
            shaft_origin,
        };
        let depth = DepthMode3d::DepthDimmed {
            occluded_alpha_scale: 0.25,
        };
        for (highlight, color, width) in [
            (GizmoHighlight3d::Idle, Color::WHITE, 2.0),
            (
                GizmoHighlight3d::Hovered,
                Color::rgb(1.0, 0.875, 0.625),
                2.5,
            ),
            (
                GizmoHighlight3d::Active,
                Color::rgb(1.0, 0.8125, 0.4375),
                3.0,
            ),
        ] {
            let primitives = gizmo_3d_primitives(
                [
                    arrow,
                    ring,
                    cube(Some(origin)),
                    cube(Some(center - Vec3::Z * 0.25)),
                    cube(Some(center - Vec3::Z * 0.125)),
                    cube(None),
                ]
                .map(|shape| GizmoVisual3d {
                    shape,
                    color: Color::WHITE,
                    highlight,
                }),
                0.25,
            );
            let stroke = OverlayStroke::new(color, width);
            let scale_handle = OverlayPrimitive3d::Cube {
                center,
                half_extent: 0.25,
                rotation,
                color,
                depth,
            };
            assert_eq!(
                primitives,
                [
                    OverlayPrimitive3d::Arrow {
                        origin,
                        direction: Vec3::X,
                        length: 4.0,
                        head_length: 0.75,
                        head_radius: 0.25,
                        shaft_width_px: width,
                        color,
                        depth,
                    },
                    OverlayPrimitive3d::Ring {
                        center,
                        normal: Vec3::Y,
                        radius: 2.0,
                        stroke,
                        depth
                    },
                    OverlayPrimitive3d::Line {
                        from: origin,
                        to: center - Vec3::Z * 0.25,
                        stroke,
                        depth,
                    },
                    scale_handle,
                    scale_handle,
                    scale_handle,
                    scale_handle,
                ]
            );
        }
    }
}
