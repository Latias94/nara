use crate::ViewportRect;
use nara_core::{Aabb3d, Mat4, Vec2, Vec3};

/// Conservative bounds in an offset reverse-Z viewport. A box crossing the near
/// plane or an invalid projection cannot safely reduce the scissor.
pub fn projected_scissor(
    clip: Mat4,
    viewport: ViewportRect,
    boxes: impl IntoIterator<Item = Aabb3d>,
) -> Option<ViewportRect> {
    let size = Vec2::new(
        viewport.physical_width as f32,
        viewport.physical_height as f32,
    );
    let mut low = size;
    let mut high = Vec2::ZERO;
    for bounds in boxes {
        let a = bounds.min();
        let b = bounds.max();
        let mut min = size;
        let mut max = Vec2::ZERO;
        let mut behind = 0;
        for x in [a.x, b.x] {
            for y in [a.y, b.y] {
                for z in [a.z, b.z] {
                    let p = clip * Vec3::new(x, y, z).extend(1.);
                    if !p.is_finite() {
                        return Some(viewport);
                    }
                    if p.w <= 0. || p.z > p.w {
                        behind += 1;
                        continue;
                    }
                    let pixel = (p.truncate().truncate() / p.w * Vec2::new(0.5, -0.5)
                        + Vec2::splat(0.5))
                        * size;
                    min = min.min(pixel);
                    max = max.max(pixel);
                }
            }
        }
        if behind == 8 {
            continue;
        }
        if behind != 0 {
            return Some(viewport);
        }
        min = min.max(Vec2::ZERO);
        max = max.min(size);
        if min.cmplt(max).all() {
            low = low.min(min);
            high = high.max(max);
        }
    }
    if !low.cmplt(high).all() {
        return None;
    }
    let [x, y] = low.floor().as_uvec2().to_array();
    let [end_x, end_y] = high.ceil().as_uvec2().to_array();
    ViewportRect::new(
        viewport.physical_x + x,
        viewport.physical_y + y,
        end_x - x,
        end_y - y,
    )
}
#[test]
fn scissor_clips_or_falls_back_at_near_plane() {
    let viewport = ViewportRect::new(3, 9, 100, 80).unwrap();
    let project = |center: Vec3| {
        projected_scissor(
            Mat4::IDENTITY,
            viewport,
            Aabb3d::new(center - Vec3::splat(0.5), center + Vec3::splat(0.5)),
        )
    };
    assert_eq!(project(Vec3::Z * 0.5), ViewportRect::new(28, 29, 50, 40));
    assert_eq!(project(Vec3::X * 3.), None);
    assert_eq!(project(Vec3::Z), Some(viewport));
}
