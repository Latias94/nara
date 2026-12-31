use super::*;

fn array_bytes(size: [u32; 3]) -> u64 {
    size.into_iter().map(u64::from).product::<u64>() * 8
}

#[test]
fn mixed_lightmaps_and_cookie_share_the_large_page_without_padding_each_layer() {
    let small = ImageExtent::new(512, 512);
    let requests = [
        ImageExtent::new(4096, 4096),
        small,
        small,
        cookie_footprint(small),
    ];
    let (size, regions) = pack(
        &requests.map(|extent| Footprint { extent, layers: 1 }),
        8192,
        256,
        256 * 1024 * 1024 / 8,
    );
    assert!(regions.iter().all(Option::is_some));
    assert_eq!(size[2], 1);
    assert!(array_bytes(size) <= 160 * 1024 * 1024);
    for (index, place) in regions.iter().enumerate() {
        let (layer, [x, y]) = place.unwrap();
        let ImageExtent { width, height } = requests[index];
        for (other, previous) in regions.iter().take(index).enumerate() {
            let (layer2, [x2, y2]) = previous.unwrap();
            let b = requests[other];
            assert!(
                layer != layer2
                    || x + width <= x2
                    || x2 + b.width <= x
                    || y + height <= y2
                    || y2 + b.height <= y
            );
        }
    }
}

#[test]
fn pack_preserves_admission_order_at_capacity() {
    let requests = [
        ImageExtent::new(8, 8),
        ImageExtent::new(4, 4),
        ImageExtent::new(4, 4),
    ];
    let (_, placements) = pack(
        &requests.map(|extent| Footprint { extent, layers: 1 }),
        8,
        2,
        64,
    );
    assert_eq!(placements, [Some((0, [0, 0])), None, None]);
}

#[test]
fn signed_and_shadowmask_pages_fit_as_one_set_or_leave_room_for_other_requests() {
    let extent = ImageExtent::new(8, 8);
    let set = Footprint { extent, layers: 5 };
    let page = Footprint { extent, layers: 1 };
    let (_, dropped) = pack(&[set, page], 8, 5, 64 * 4);
    assert_eq!(dropped, [None, Some((0, [0, 0]))]);
    let (size, placed) = pack(&[set, set], 16, 5, 64 * 10);
    assert_eq!(size[2], 5);
    assert!(placed.iter().all(Option::is_some) && placed[0] != placed[1]);
}

#[test]
fn two_five_page_sets_fit_in_250_mib() {
    let requests = [2048, 1152].map(|side| Footprint {
        extent: ImageExtent::new(side, side),
        layers: 5,
    });
    let (size, placed) = pack(&requests, 8192, 256, 256 * 1024 * 1024 / 8);
    assert_eq!(placed, [Some((0, [0, 0])), Some((0, [0, 2048]))]);
    assert_eq!(array_bytes(size), 250 * 1024 * 1024);
}

#[test]
fn oversized_primary_and_zero_layer_requests_do_not_corrupt_admission() {
    let footprint = |layers| Footprint {
        extent: ImageExtent::new(8, 8),
        layers,
    };
    let (size, placements) = pack_prioritized(
        &[footprint(0), footprint(1)],
        usize::MAX,
        8,
        1,
        64,
        |_, _, n| n,
    );
    assert_eq!(size, [8, 8, 1]);
    assert_eq!(placements, [None, Some((0, [0, 0]))]);
}
