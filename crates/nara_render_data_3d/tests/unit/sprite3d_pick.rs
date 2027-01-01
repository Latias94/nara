use super::*;

mod hdr_pick_tests {
    use super::*;
    use nara_asset::image::{ImageColorSpace, ImageExtent, f32_to_f16};

    #[test]
    fn sprite3d_pick_samples_rgba16f_alpha_instead_of_always_passing() {
        // Left texel alpha = 0.0 (transparent), right texel alpha = 1.0 (opaque), bright HDR RGB.
        let mut pixels = Vec::with_capacity(2 * 8);
        for px in [[12.0_f32, 4.0, 1.0, 0.0], [12.0, 4.0, 1.0, 1.0]] {
            for lane in px {
                pixels.extend_from_slice(&f32_to_f16(lane).to_le_bytes());
            }
        }
        let image = Arc::new(
            ImageAsset::new(
                ImageExtent::new(2, 1),
                ImageFormat::Rgba16Float,
                ImageColorSpace::Linear,
                pixels,
            )
            .unwrap(),
        );
        let quad = Sprite3dPickQuad {
            entity: Entity::PLACEHOLDER,
            render_layers: RenderLayers::DEFAULT,
            center: Vec3::ZERO,
            right_half: Vec3::X,
            up_half: Vec3::Y,
            uv_min: Vec2::ZERO,
            uv_max: Vec2::ONE,
            flip_x: false,
            flip_y: false,
            alpha_cutoff: 0.5,
            double_sided: true,
            sharp_bilinear: true,
            outline_alpha: 0.0,
            outline_width_texels: 0.0,
            sort_key: 0.0,
            image: Some(image),
        };
        let left_ray = Ray3d::new(Vec3::new(-0.5, 0.0, 2.0), Vec3::NEG_Z).unwrap();
        let right_ray = Ray3d::new(Vec3::new(0.5, 0.0, 2.0), Vec3::NEG_Z).unwrap();
        assert!(quad.intersect_ray(left_ray, 10.0).is_none());
        assert!(quad.intersect_ray(right_ray, 10.0).is_some());
        for uv_min in [Vec2::NAN, Vec2::splat(2.0)] {
            let invalid = Sprite3dPickQuad {
                uv_min,
                ..quad.clone()
            };
            assert!(invalid.intersect_ray(right_ray, 10.0).is_none());
        }
    }

    #[test]
    fn sprite3d_pick_samples_streamable_tail_quadrants_with_zero_provider_calls() {
        use nara_asset::image::{
            ImageContentHash, ImageFlags, ImageMipLoadError, ImageMipProvider,
            StreamableImageDescriptor,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingProvider(AtomicUsize, PresentedSpriteQuads<u64>, Arc<AtomicUsize>);
        impl Drop for CountingProvider {
            fn drop(&mut self) {
                assert!(self.1.presentations().is_empty());
                self.2.fetch_add(1, Ordering::Relaxed);
            }
        }
        let table = PresentedSpriteQuads::default();
        let drops = Arc::new(AtomicUsize::new(0));
        impl ImageMipProvider for CountingProvider {
            fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Err(ImageMipLoadError::Io(std::io::Error::other(format!(
                    "unexpected mip {level}"
                ))))
            }
        }

        // Logical 256x256 image with 64x64 resident tail (tail_base_mip = 2).
        // Top-left (x < half, y < half) and bottom-right (x >= half, y >= half) are opaque;
        // top-right and bottom-left are transparent.
        let extent = ImageExtent::new(256, 256);
        let mip_count = extent.mip_level_count();
        let tail_base_mip = 2;
        let mut tail = Vec::new();
        for level in tail_base_mip..mip_count {
            let ext = extent.mip_extent(level).unwrap();
            for y in 0..ext.height {
                for x in 0..ext.width {
                    let opaque = (x < ext.width / 2) == (y < ext.height / 2);
                    tail.extend_from_slice(&[255, 255, 255, if opaque { 255 } else { 0 }]);
                }
            }
        }
        let provider = Arc::new(CountingProvider(
            AtomicUsize::new(0),
            table.clone(),
            drops.clone(),
        ));
        let image = Arc::new(ImageAsset::from_streamable(
            StreamableImageDescriptor::new(
                extent,
                ImageFormat::Rgba8,
                ImageColorSpace::Srgb,
                ImageFlags::empty(),
                mip_count,
                tail_base_mip,
                ImageContentHash::for_streamable(
                    extent,
                    ImageFormat::Rgba8,
                    ImageColorSpace::Srgb,
                    ImageFlags::empty(),
                    mip_count,
                    [17; 32],
                    b"sprite3d",
                ),
                tail,
                Arc::clone(&provider) as Arc<dyn ImageMipProvider>,
            )
            .unwrap(),
        ));

        for sharp_bilinear in [true, false] {
            let quad = Sprite3dPickQuad {
                entity: Entity::PLACEHOLDER,
                render_layers: RenderLayers::DEFAULT,
                center: Vec3::ZERO,
                right_half: Vec3::X,
                up_half: Vec3::Y,
                uv_min: Vec2::ZERO,
                uv_max: Vec2::ONE,
                flip_x: false,
                flip_y: false,
                alpha_cutoff: 0.5,
                double_sided: true,
                sharp_bilinear,
                outline_alpha: 0.0,
                outline_width_texels: 0.0,
                sort_key: 0.0,
                image: Some(Arc::clone(&image)),
            };
            let mut batch = Sprite3dPickBatch::default();
            batch.push(quad.clone(), Vec3::ZERO, Vec3::ZERO);
            table.publish(
                RenderTarget::PrimaryWindow,
                1,
                [(RenderViewId::try_acquire().unwrap(), Arc::new(batch))].into(),
            );
            // Quad world mapping: (-x, +y) => top-left UV (u=0.25, v=0.25) => opaque
            let tl = Ray3d::new(Vec3::new(-0.5, 0.5, 2.0), Vec3::NEG_Z).unwrap();
            // (+x, +y) => top-right UV (u=0.75, v=0.25) => transparent
            let tr = Ray3d::new(Vec3::new(0.5, 0.5, 2.0), Vec3::NEG_Z).unwrap();
            // (-x, -y) => bottom-left UV (u=0.25, v=0.75) => transparent
            let bl = Ray3d::new(Vec3::new(-0.5, -0.5, 2.0), Vec3::NEG_Z).unwrap();
            // (+x, -y) => bottom-right UV (u=0.75, v=0.75) => opaque
            let br = Ray3d::new(Vec3::new(0.5, -0.5, 2.0), Vec3::NEG_Z).unwrap();

            assert!(
                quad.intersect_ray(tl, 10.0).is_some(),
                "top-left should hit"
            );
            assert!(
                quad.intersect_ray(tr, 10.0).is_none(),
                "top-right should miss"
            );
            assert!(
                quad.intersect_ray(bl, 10.0).is_none(),
                "bottom-left should miss"
            );
            assert!(
                quad.intersect_ray(br, 10.0).is_some(),
                "bottom-right should hit"
            );
        }
        assert_eq!(provider.0.load(Ordering::Relaxed), 0);
        drop((provider, image));
        table.discard(RenderTarget::PrimaryWindow, 1);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }
}

#[test]
fn pipelines_merge_and_window_receipts_select_only_the_displayed_submission() {
    let table = PresentedSpriteQuads::default();
    let target = RenderTarget::PrimaryWindow;
    let [a, b, hidden] = std::array::from_fn(|_| RenderViewId::try_acquire().unwrap());
    let stage = |stamp, id| table.stage(target, stamp, &[a, b], [(id, Arc::default())].into());
    stage(1, a);
    stage(1, b);
    stage(1, hidden);
    table.stage_with(
        target,
        1,
        || panic!("compositing repeated"),
        Default::default(),
    );
    table.confirm(target, 1);
    stage(2, a);
    assert!(table.snapshot(target, a, 1).is_some());
    assert!(table.snapshot(target, b, 1).is_some());
    assert!(table.snapshot(target, hidden, 1).is_none());
    assert!(table.snapshot(target, a, 2).is_none());
    table.discard(target, 2);
    table.confirm(target, 2);
    assert!(table.snapshot(target, a, 1).is_some());
    stage(3, a);
    stage(4, b);
    table.confirm(target, 4);
    assert!(table.snapshot(target, b, 4).is_some());
    table.confirm(target, 3);
    assert!(table.snapshot(target, a, 3).is_some());
    assert!(table.snapshot(target, b, 4).is_none());
    for i in 5..100 {
        stage(i, b);
    }
    assert_eq!(table.stamps().len(), 9);
    assert!(table.snapshot(target, a, 3).is_some());
}

#[test]
fn pick_hardening_covers_gram_f64_fallback_alpha_sharp_outline_and_retained_sync() {
    // P2-09: nearly parallel axes admitted in f64 solve consistently in ray picking.
    let mut quad = Sprite3dPickQuad {
        entity: Entity::from_bits(11),
        render_layers: RenderLayers::DEFAULT,
        center: Vec3::ZERO,
        right_half: Vec3::new(3.0, 3.0, 0.0),
        up_half: Vec3::new(3.0, 3.0012, 0.0),
        uv_min: Vec2::ZERO,
        uv_max: Vec2::ONE,
        flip_x: false,
        flip_y: false,
        double_sided: true,
        alpha_cutoff: 0.5,
        sharp_bilinear: false,
        outline_width_texels: 0.0,
        outline_alpha: 0.0,
        sort_key: 0.0,
        image: None,
    };
    let ray = Ray3d::new(Vec3::new(0.0, 0.0, 2.0), Vec3::NEG_Z).unwrap();
    assert!(quad.intersect_ray(ray, 10.0).is_some());

    // P2-10: missing image uses 1.0-alpha white fallback; cutoff > 1.0 must discard.
    quad.alpha_cutoff = 2.0;
    assert!(quad.intersect_ray(ray, 10.0).is_none());

    // P2-12: sharp bilinear snaps both base and outline neighbor center to texel centers.
    let mut bytes = Vec::with_capacity(256 * 2 * 4);
    for _y in 0..2 {
        for x in 0..256 {
            bytes.extend_from_slice(&[255, 255, 255, if x < 128 { 255 } else { 0 }]);
        }
    }
    let image = Arc::new(
        nara_asset::image::ImageAsset::new(
            nara_asset::image::ImageExtent::new(256, 2),
            ImageFormat::Rgba8,
            nara_asset::image::ImageColorSpace::Linear,
            bytes,
        )
        .expect("rgba8"),
    );
    let sharp = Sprite3dPickQuad {
        entity: Entity::from_bits(12),
        render_layers: RenderLayers::DEFAULT,
        center: Vec3::ZERO,
        right_half: Vec3::new(1.0, 0.0, 0.0),
        up_half: Vec3::new(0.0, 1.0, 0.0),
        uv_min: Vec2::ZERO,
        uv_max: Vec2::ONE,
        flip_x: false,
        flip_y: false,
        double_sided: true,
        alpha_cutoff: 0.75,
        sharp_bilinear: true,
        outline_width_texels: 1.0,
        outline_alpha: 1.0,
        sort_key: 0.0,
        image: Some(image),
    };
    // u = 128.9 / 256 => local_x = 2*u - 1. Snaps to 128.5, left neighbor 127.5 is opaque.
    let u = 128.9_f32 / 256.0;
    let x = 2.0 * u - 1.0;
    let outline_ray = Ray3d::new(Vec3::new(x, 0.0, 2.0), Vec3::NEG_Z).unwrap();
    assert!(sharp.intersect_ray(outline_ray, 10.0).is_some());

    // P1-03: same RenderViewId retained on Image A and redirected to Image B keeps both
    // target snapshots and deterministically selects the newer confirmation in sync_views.
    let table = PresentedSpriteQuads::default();
    let view = RenderViewId::try_acquire().unwrap();
    let img_a = RenderTarget::Image(nara_render_data::RenderImage2d::allocate_handle().unwrap());
    let img_b = RenderTarget::Image(nara_render_data::RenderImage2d::allocate_handle().unwrap());
    let mut batch_a = Sprite3dPickBatch::default();
    batch_a.push(sharp.clone(), Vec3::ZERO, Vec3::ZERO);
    let mut batch_b = Sprite3dPickBatch::default();
    let mut quad_b = sharp;
    quad_b.entity = Entity::from_bits(99);
    batch_b.push(quad_b, Vec3::ZERO, Vec3::ZERO);
    table.publish(img_a, 1u64, [(view, Arc::new(batch_a))].into());
    table.publish(img_b, 2u64, [(view, Arc::new(batch_b))].into());
    assert_eq!(
        table.snapshot(img_a, view, 1).unwrap().quads()[0].entity,
        Entity::from_bits(12)
    );
    assert_eq!(
        table.snapshot(img_b, view, 2).unwrap().quads()[0].entity,
        Entity::from_bits(99)
    );
    let mut snap = Sprite3dPickSnapshot::default();
    table.sync_views(&mut snap);
    assert_eq!(snap.views[&view].quads()[0].entity, Entity::from_bits(99));
}

#[test]
fn sprite_pick_preserves_f64_precision_and_positive_zero_at_large_coordinates() {
    // Non-power-of-2 distance at 2^26 where f32 relative truncation introduces a 1m error.
    let base = 67_108_864.0_f32;
    let quad = Sprite3dPickQuad {
        entity: Entity::from_bits(7),
        render_layers: RenderLayers::DEFAULT,
        center: Vec3::new(0.0, 0.0, base),
        right_half: Vec3::new(2.0, 0.0, 0.0),
        up_half: Vec3::new(0.0, 2.0, 0.5),
        uv_min: Vec2::ZERO,
        uv_max: Vec2::ONE,
        flip_x: false,
        flip_y: false,
        double_sided: true,
        alpha_cutoff: 0.0,
        sharp_bilinear: false,
        outline_width_texels: 0.0,
        outline_alpha: 0.0,
        sort_key: 0.0,
        image: None,
    };
    let ray = Ray3d::new(Vec3::new(0.0, 0.0, 1.0), Vec3::Z).unwrap();
    let (hit, dist_f64) = quad
        .intersect_split_precise(ray, base, Vec3::new(0.0, 0.0, base), Vec3::ZERO)
        .expect("large-world hit");
    assert_eq!(dist_f64, f64::from(base) - 1.0);
    assert!((hit.uv.x - 0.5).abs() < 1e-6);
    assert!((hit.uv.y - 0.5).abs() < 1e-6);

    // Front-facing ray originating on the quad plane must produce +0.0 (never -0.0).
    let on_plane = Sprite3dPickQuad {
        center: Vec3::ZERO,
        right_half: Vec3::X,
        up_half: Vec3::Y,
        ..quad
    };
    let plane_ray = Ray3d::new(Vec3::ZERO, Vec3::NEG_Z).unwrap();
    let (zero_hit, zero_f64) = on_plane
        .intersect_split_precise(plane_ray, 10.0, Vec3::ZERO, Vec3::ZERO)
        .expect("on-plane hit");
    assert_eq!(zero_hit.distance.to_bits(), 0.0_f32.to_bits());
    assert_eq!(zero_f64.to_bits(), 0.0_f64.to_bits());
}
