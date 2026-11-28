use nara_asset::image::ImageExtent;
use nara_ui::kernel::UiNineSlice;

use super::{Geometry, PaintError, Projection, Quad, Scissor};

impl Geometry {
    pub(super) fn image_slices(
        &mut self,
        place: Projection,
        clip: Scissor,
        quad: Quad,
        extent: ImageExtent,
        slice: UiNineSlice,
    ) -> Result<(), PaintError> {
        let [left, top, right, bottom] = quad.bounds;
        let [min_u, min_v, max_u, max_v] = quad.uv;
        let [left_border, right_border, top_border, bottom_border] = slice.borders();
        let x = SliceAxis::new(
            [left, right],
            [min_u, max_u],
            [left_border, right_border],
            extent.width,
            place.scale,
        );
        let y = SliceAxis::new(
            [top, bottom],
            [min_v, max_v],
            [top_border, bottom_border],
            extent.height,
            place.scale,
        );

        for row in 0..3 {
            for column in 0..3 {
                let bounds = [
                    x.edges[column],
                    y.edges[row],
                    x.edges[column + 1],
                    y.edges[row + 1],
                ];
                if clip.intersects(bounds) {
                    self.quad(
                        place,
                        clip,
                        Quad {
                            bounds,
                            uv: [x.uv[column], y.uv[row], x.uv[column + 1], y.uv[row + 1]],
                            color: quad.color,
                            texture: quad.texture,
                            ..Quad::default()
                        },
                    )?;
                }
            }
        }
        Ok(())
    }
}

struct SliceAxis {
    edges: [i32; 4],
    uv: [f32; 4],
}

impl SliceAxis {
    fn new(bounds: [i32; 2], uv: [f32; 2], borders: [f32; 2], pixels: u32, scale: f32) -> Self {
        let [uv_start, uv_end] = uv.map(f64::from);
        let [start, end] = bounds.map(f64::from);
        let source_size = (uv_end - uv_start) * f64::from(pixels);
        let source = split_axis(source_size, borders.map(f64::from));
        let scale = f64::from(scale);
        let target = split_axis(
            end - start,
            [source[1] * scale, (source_size - source[2]) * scale],
        );
        Self {
            edges: target.map(|position| (start + position).round() as i32),
            uv: source.map(|pixel| (uv_start + pixel / f64::from(pixels)) as f32),
        }
    }
}

fn split_axis(length: f64, [start, end]: [f64; 2]) -> [f64; 4] {
    let sum = start + end;
    if sum >= length {
        let meeting = length * (start / sum);
        [0.0, meeting, meeting, length]
    } else {
        [0.0, start, length - end, length]
    }
}

#[cfg(test)]
mod tests {
    use super::SliceAxis;

    #[test]
    fn sliced_axis_collapses_source_and_target_independently() {
        let source_and_target = SliceAxis::new([2, 5], [0.25, 0.75], [30.0, 10.0], 16, 1.5);
        assert_eq!(source_and_target.edges, [2, 4, 4, 5]);
        assert_eq!(source_and_target.uv, [0.25, 0.625, 0.625, 0.75]);

        let target = SliceAxis::new([7, 12], [0.25, 0.75], [2.0, 1.0], 16, 2.0);
        assert_eq!(target.edges, [7, 10, 10, 12]);
        assert_eq!(target.uv, [0.25, 0.375, 0.6875, 0.75]);
    }
}
