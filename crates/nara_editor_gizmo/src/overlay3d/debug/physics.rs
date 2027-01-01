use super::*;

/// World-space authored 3D joint anchor link, primary axis, and optional angular limit arc.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JointOverlay3d {
    pub anchor_a: Vec3,
    pub anchor_b: Vec3,
    /// Primary hinge or slider axis in world space.
    pub axis: Vec3,
    /// Optional angular limits `(min_rad, max_rad)` drawn around `axis` at `anchor_a`.
    pub angular_limits: Option<(f32, f32)>,
    /// Visual scale of axis and anchor markers in world units.
    pub scale: f32,
    pub selected: bool,
}

/// Builds 3D debug primitives for an authored joint: anchor markers, anchor link segment,
/// primary axis arrow, and optional angular limit fan.
#[must_use]
pub fn joint_3d_primitives(joint: JointOverlay3d, depth: DepthMode3d) -> Vec<OverlayPrimitive3d> {
    if !joint.anchor_a.is_finite()
        || !joint.anchor_b.is_finite()
        || !joint.axis.is_finite()
        || !positive_finite(joint.scale)
    {
        return Vec::new();
    }
    let Some(axis) = normalized(joint.axis) else {
        return Vec::new();
    };
    let depth = finite_depth(depth);
    let anchor_color = if joint.selected {
        Color::rgb(1.0, 0.72, 0.16)
    } else {
        Color::rgb(0.24, 0.78, 0.96)
    };
    let axis_color = if joint.selected {
        Color::rgb(1.0, 0.45, 0.12)
    } else {
        Color::rgb(0.96, 0.84, 0.24)
    };
    let anchor_stroke = OverlayStroke::new(anchor_color, if joint.selected { 2.5 } else { 1.75 });
    let link_stroke = OverlayStroke::new(Color::rgba(0.72, 0.86, 1.0, 0.85), 1.5);
    let axis_stroke = OverlayStroke::new(axis_color, if joint.selected { 2.5 } else { 2.0 });

    let mut primitives = Vec::new();
    let cross_half = joint.scale * 0.22;
    push_cross(
        &mut primitives,
        joint.anchor_a,
        cross_half,
        anchor_stroke,
        depth,
    );
    if joint.anchor_a != joint.anchor_b {
        push_cross(
            &mut primitives,
            joint.anchor_b,
            cross_half,
            anchor_stroke,
            depth,
        );
        push_line(
            &mut primitives,
            joint.anchor_a,
            joint.anchor_b,
            link_stroke,
            depth,
        );
    }

    let axis_start = joint.anchor_a - axis * (joint.scale * 0.5);
    let axis_length = joint.scale * 1.25;
    let head_length = joint.scale * 0.24;
    let head_radius = joint.scale * 0.08;
    let bounds = axis_start.abs() + (axis * axis_length).abs() + Vec3::splat(head_radius);
    if axis_length > 0.0 && head_length > 0.0 && head_radius > 0.0 && bounds.is_finite() {
        primitives.push(OverlayPrimitive3d::Arrow {
            origin: axis_start,
            direction: axis,
            length: axis_length,
            head_length,
            head_radius,
            shaft_width_px: axis_stroke.width_px,
            color: axis_color,
            depth,
        });
    }

    if let Some((min_angle, max_angle)) = joint.angular_limits
        && min_angle.is_finite()
        && max_angle.is_finite()
        && min_angle <= max_angle
    {
        let span = (max_angle - min_angle).min(TAU);
        let radius = joint.scale * 0.55;
        let (u, v) = axis.any_orthonormal_pair();
        let limit_stroke = OverlayStroke::new(Color::rgba(0.98, 0.56, 0.18, 0.90), 1.5);
        let point_at = |angle: f32| {
            let (sin, cos) = angle.sin_cos();
            joint.anchor_a + (u * cos + v * sin) * radius
        };
        let start_pt = point_at(min_angle);
        let end_pt = point_at(min_angle + span);
        push_line(
            &mut primitives,
            joint.anchor_a,
            start_pt,
            limit_stroke,
            depth,
        );
        push_line(&mut primitives, joint.anchor_a, end_pt, limit_stroke, depth);
        let segments = ((span / TAU) * RING_SEGMENTS as f32)
            .ceil()
            .clamp(4.0, RING_SEGMENTS as f32) as usize;
        let mut prev = start_pt;
        for step in 1..=segments {
            let angle = min_angle + span * (step as f32 / segments as f32);
            let next = point_at(angle);
            push_line(&mut primitives, prev, next, limit_stroke, depth);
            prev = next;
        }
    }

    primitives
}

/// Reason a character capsule clearance probe failed at a doorway or obstacle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClearanceBlockKind3d {
    /// Horizontal width/radius is narrower than the character capsule radius.
    Radius,
    /// Overhead ceiling/lintel clearance is shorter than the character capsule height.
    Headroom,
    /// Solid overlap or combined vertical and horizontal obstruction.
    SolidOverlap,
}

/// World-space character controller capsule clearance probe diagnostic.
/// Draws green when `clear` is true and red when blocked, including contact normal and deficit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CharacterClearanceOverlay3d {
    /// Center of the upright Y-aligned capsule in world space.
    pub center: Vec3,
    /// Half-height of the cylindrical middle segment (total height = `2 * (half_height + radius)`).
    pub half_height: f32,
    /// Capsule radius in world units.
    pub radius: f32,
    /// True when the capsule fits cleanly without obstruction.
    pub clear: bool,
    /// Positive clearance deficit in world units when blocked (`0.0` when clear).
    pub clearance_deficit: f32,
    /// Optional contact/obstruction point on the blocking geometry.
    pub contact_point: Option<Vec3>,
    /// Optional outward contact normal pointing away from the blocking surface.
    pub contact_normal: Option<Vec3>,
    /// Optional diagnostic classification of the obstruction.
    pub block_kind: Option<ClearanceBlockKind3d>,
}

/// Builds 3D debug primitives for a character capsule clearance probe (green = clear, red = blocked)
/// plus ground footprint, headroom ring, contact marker, normal arrow, and clearance deficit bar.
#[must_use]
pub fn character_clearance_3d_primitives(
    probe: CharacterClearanceOverlay3d,
    depth: DepthMode3d,
) -> Vec<OverlayPrimitive3d> {
    if !probe.center.is_finite()
        || !probe.half_height.is_finite()
        || probe.half_height < 0.0
        || !positive_finite(probe.radius)
        || !probe.clearance_deficit.is_finite()
    {
        return Vec::new();
    }
    let depth = finite_depth(depth);
    let primary_color = if probe.clear {
        Color::rgb(0.18, 0.88, 0.42)
    } else {
        Color::rgb(0.96, 0.22, 0.22)
    };
    let primary_stroke = OverlayStroke::new(primary_color, 2.0);
    let mut primitives = collider_3d_primitives(
        Affine3A::from_translation(probe.center),
        ColliderOverlay3d::Capsule {
            half_height: probe.half_height,
            radius: probe.radius,
        },
        primary_stroke,
        depth,
    );

    let total_half_height = probe.half_height + probe.radius;
    let foot_center = probe.center - Vec3::Y * total_half_height;
    let head_center = probe.center + Vec3::Y * total_half_height;
    let guide_stroke = OverlayStroke::new(
        Color::rgba(primary_color.r, primary_color.g, primary_color.b, 0.65),
        1.25,
    );
    push_ring(
        &mut primitives,
        foot_center,
        Vec3::Y,
        probe.radius,
        guide_stroke,
        depth,
    );
    push_ring(
        &mut primitives,
        head_center,
        Vec3::Y,
        probe.radius * 0.85,
        guide_stroke,
        depth,
    );

    if !probe.clear {
        let marker = probe
            .contact_point
            .filter(|point| point.is_finite())
            .unwrap_or(probe.center);
        let contact_color = match probe.block_kind {
            Some(ClearanceBlockKind3d::Headroom) => Color::rgb(1.0, 0.62, 0.12),
            Some(ClearanceBlockKind3d::Radius | ClearanceBlockKind3d::SolidOverlap) | None => {
                Color::rgb(1.0, 0.28, 0.20)
            }
        };
        let contact_stroke = OverlayStroke::new(contact_color, 2.5);
        push_cross(
            &mut primitives,
            marker,
            (probe.radius * 0.35).max(0.06),
            contact_stroke,
            depth,
        );
        if let Some(normal) = probe.contact_normal.and_then(normalized) {
            let deficit = probe.clearance_deficit.max(0.0);
            let arrow_len = deficit.max(probe.radius * 0.75).max(0.2);
            let head_len = (arrow_len * 0.28).min(0.18);
            let head_rad = (head_len * 0.42).max(0.02);
            let bounds = marker.abs() + (normal * arrow_len).abs() + Vec3::splat(head_rad);
            if bounds.is_finite() {
                primitives.push(OverlayPrimitive3d::Arrow {
                    origin: marker,
                    direction: normal,
                    length: arrow_len,
                    head_length: head_len,
                    head_radius: head_rad,
                    shaft_width_px: 2.5,
                    color: contact_color,
                    depth,
                });
            }
            if deficit > 1.0e-4 {
                let deficit_stroke = OverlayStroke::new(Color::rgb(1.0, 0.90, 0.18), 3.0);
                push_line(
                    &mut primitives,
                    marker,
                    marker + normal * deficit,
                    deficit_stroke,
                    depth,
                );
            }
        }
    }

    primitives
}

/// World-space doorway callout overlay highlighting walkable vs blocked opening dimensions
/// against a required character capsule width and height.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DoorwayCalloutOverlay3d {
    /// Center of the doorway threshold on the floor.
    pub center: Vec3,
    /// Horizontal axis spanning left-to-right across the doorway jambs.
    pub width_axis: Vec3,
    /// Measured clear horizontal opening width between jambs.
    pub opening_width: f32,
    /// Measured clear vertical opening height from floor to lintel.
    pub opening_height: f32,
    /// Required character capsule width (`2 * radius`).
    pub required_width: f32,
    /// Required character capsule total height (`2 * (half_height + radius)`).
    pub required_height: f32,
    /// True when both width and height satisfy the character capsule.
    pub walkable: bool,
}

/// Builds 3D debug wireframe callouts for a doorway portal: green when walkable, red with
/// explicit width/headroom deficit guides when blocked.
#[must_use]
pub fn doorway_callout_3d_primitives(
    callout: DoorwayCalloutOverlay3d,
    depth: DepthMode3d,
) -> Vec<OverlayPrimitive3d> {
    if !callout.center.is_finite()
        || !callout.width_axis.is_finite()
        || !positive_finite(callout.opening_width)
        || !positive_finite(callout.opening_height)
        || !positive_finite(callout.required_width)
        || !positive_finite(callout.required_height)
    {
        return Vec::new();
    }
    let Some(width_axis) = normalized(callout.width_axis) else {
        return Vec::new();
    };
    let depth = finite_depth(depth);
    let portal_color = if callout.walkable {
        Color::rgb(0.18, 0.88, 0.42)
    } else {
        Color::rgb(0.96, 0.22, 0.22)
    };
    let portal_stroke = OverlayStroke::new(portal_color, 2.25);

    let half_w = callout.opening_width * 0.5;
    let bl = callout.center - width_axis * half_w;
    let br = callout.center + width_axis * half_w;
    let tl = bl + Vec3::Y * callout.opening_height;
    let tr = br + Vec3::Y * callout.opening_height;

    let mut primitives = Vec::new();
    push_line(&mut primitives, bl, br, portal_stroke, depth);
    push_line(&mut primitives, bl, tl, portal_stroke, depth);
    push_line(&mut primitives, br, tr, portal_stroke, depth);
    push_line(&mut primitives, tl, tr, portal_stroke, depth);

    if !callout.walkable {
        let warn_stroke = OverlayStroke::new(Color::rgb(1.0, 0.72, 0.14), 2.0);
        // Cross out the blocked portal opening.
        push_line(&mut primitives, bl, tr, warn_stroke, depth);
        push_line(&mut primitives, br, tl, warn_stroke, depth);

        // Highlight required width frame when narrower than the character capsule diameter.
        if callout.opening_width < callout.required_width {
            let req_half = callout.required_width * 0.5;
            let mid_y = Vec3::Y * (callout.opening_height * 0.5);
            let req_l = callout.center - width_axis * req_half + mid_y;
            let req_r = callout.center + width_axis * req_half + mid_y;
            let deficit_stroke = OverlayStroke::new(Color::rgb(1.0, 0.26, 0.22), 2.75);
            push_line(&mut primitives, req_l, req_r, deficit_stroke, depth);
        }

        // Highlight required headroom bar when shorter than the character capsule height.
        if callout.opening_height < callout.required_height {
            let lintel_mid = callout.center + Vec3::Y * callout.opening_height;
            let req_top = callout.center + Vec3::Y * callout.required_height;
            let deficit_stroke = OverlayStroke::new(Color::rgb(1.0, 0.60, 0.12), 2.75);
            push_line(&mut primitives, lintel_mid, req_top, deficit_stroke, depth);
            push_line(
                &mut primitives,
                req_top - width_axis * half_w,
                req_top + width_axis * half_w,
                deficit_stroke,
                depth,
            );
        }
    }

    primitives
}
