use super::*;
#[test]
fn transmission_layers_preserve_overlap_order_and_max_mip() {
    let mut scratch = Vec::new();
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
