use super::*;

const SLOPE_EPSILON: f32 = 1.0e-5;
pub(crate) fn project_tangent(vector: Vec2, normal: Vec2) -> Vec2 {
    let (vx, vy) = (f64::from(vector.x), f64::from(vector.y));
    let (nx, ny) = (f64::from(normal.x), f64::from(normal.y));
    let n2 = nx * nx + ny * ny;
    if n2 <= f64::EPSILON {
        return vector;
    }
    let dot = (vx * nx + vy * ny) / n2;
    if dot < 0.0 {
        Vec2::new((vx - dot * nx) as f32, (vy - dot * ny) as f32)
    } else {
        vector
    }
}

pub(crate) fn slide_along_surface(
    desired: Vec2,
    remaining: Vec2,
    normal: Vec2,
    up: Vec2,
    is_wall: bool,
    is_nonslip_slope: bool,
    length_unit: f32,
) -> Vec2 {
    let slide = project_tangent(remaining, normal);
    let horiz_input = desired - up * desired.dot(up);
    let horiz_slide = project_tangent(horiz_input, normal);
    let eps = SLOPE_EPSILON * remaining.length().max(length_unit);
    let horiz_eps = SLOPE_EPSILON * horiz_input.length().max(length_unit);
    let climbing = slide.dot(up) > eps;
    let climbing_intent = desired.dot(up) > SLOPE_EPSILON * length_unit;
    let slipping = slide.dot(up) < -eps;
    let slipping_intent = horiz_slide.dot(up) < -horiz_eps;

    let allowed = if (is_wall && climbing && !climbing_intent)
        || (is_nonslip_slope && slipping && !slipping_intent)
    {
        normal * remaining.dot(normal).max(0.0)
    } else {
        slide
    };
    allowed + normal * (NORMAL_NUDGE * length_unit)
}
