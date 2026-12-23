use super::*;
#[test]
fn transmission_layers_preserve_overlap_order_and_max_mip() {
    let mut scratch = Default::default();
    let rect = |x| nara_render_core::ViewportRect::new(x, 0, 10, 20).unwrap();
    let windows = (0..20).map(|i| (rect(10 * i), i % 4));
    assert_eq!(transmission_layer(&mut scratch, windows.clone()), (20, 3));
    assert_eq!(
        transmission_layer(&mut scratch, windows.chain([(rect(4), 8), (rect(250), 4)])),
        (20, 3)
    );
    assert_eq!(
        transmission_layer(&mut scratch, [(rect(4), 8), (rect(250), 4)].into_iter()),
        (2, 8)
    );
}

#[test]
fn spatial_layers_match_pairwise_reference() {
    use nara_render_core::ViewportRect;
    let mut grid = Default::default();
    let mut rects = (0..1024)
        .map(|i| {
            (
                ViewportRect::new(i % 32 * 40, i / 32 * 40, 40, 40).unwrap(),
                i % 7,
            )
        })
        .collect::<Vec<_>>();
    rects.extend((0..900).map(|i| {
        (
            ViewportRect::new(i * 73 % 811, i * 311 % 601, 1 + i % 150, 3 + i % 211).unwrap(),
            i % 5,
        )
    }));
    rects.push((ViewportRect::new(0, 0, 4096, 4096).unwrap(), 8));
    let mut rest = rects.as_slice();
    while !rest.is_empty() {
        let mut count = 0;
        let mut mip = 0;
        for &(r, level) in rest {
            if rest[..count].iter().any(|(a, _)| {
                a.physical_x < r.physical_x + r.physical_width
                    && r.physical_x < a.physical_x + a.physical_width
                    && a.physical_y < r.physical_y + r.physical_height
                    && r.physical_y < a.physical_y + a.physical_height
            }) {
                break;
            }
            count += 1;
            mip = mip.max(level);
        }
        assert_eq!(
            transmission_layer(&mut grid, rest.iter().copied()),
            (count, mip)
        );
        rest = &rest[count..];
    }
}
